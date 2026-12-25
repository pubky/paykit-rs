//! The app's own record: Paykit's member `protocols.paykit`, with the app's public Payment
//! Endpoints and the Payment Endpoint Identifiers its payment method pays (Paykit spec 4,
//! Paykit wire 3.2).
//!
//! After a restore, public mutations wait for the identity-confirmed first read, and
//! scheduled upkeep runs only after a completed read (Dispatch spec 12.4). After a load,
//! the first edit of the record reads the feed to its end before it builds and signs:
//! another device of the app may have signed a newer record while this one was closed, and
//! the Dispatch keeps the later `updated_at`, so a record built on the one this handle held
//! would replace it (Dispatch spec 4.2, Paykit spec 4). The read's events reach the host in
//! its next receive summary. Until one of the reads `Paykit::read_before_record_edit` makes
//! has reached the end of the feed, those reads run none of the record's upkeep, which would
//! sign from the copy held: their upkeep, `accepts` included, waits for the read that gets
//! there. A load of a store still in reconciliation resumes the restore's first read, and the
//! reads `Paykit::first_read_before_writing` makes for it before the edit's own follow the
//! restore's rule: `accepts` aligned before the read, and the upkeep after the completed first
//! read, even one that didn't reach the end of the feed (Dispatch spec 12.4). A host's receive
//! runs the upkeep as at any other time. Only the first edit after a load is covered: a handle
//! that stays open without receiving builds its next edit on the record it holds, and
//! another device's newer record signed meanwhile is replaced the same way.
//!
//! A change of Paykit's member the client holds aside is told to the host before anything
//! of the record is signed (`Paykit::held_change_settled`), and before a receive reaches
//! the own Dispatch or a listing of the records starts, where a read can take a renewed
//! certificate and sign the record with it (`Paykit::held_change_settled_before_read`).
//!
//! **Publishing.** Each public endpoint is one entry of the record's `public_endpoints`, by
//! its Payment Endpoint Identifier; [`Paykit::set_public_endpoint`],
//! [`Paykit::remove_public_endpoint`] and [`Paykit::set_public_endpoints`] change them, and
//! [`Paykit::own_public_endpoints`] lists the ones the app's record holds. Once a change can be signed,
//! the Dispatch client keeps the new record, delivers it to the own Dispatch with
//! `app.put` and then writes to the own Homeserver, in that order and in the same bytes
//! (Dispatch spec 4.2, [`pubky_dispatch_client::app::App::set_protocol_member_with_expiry`]). A delivery
//! or a Homeserver write that fails stays owed by the client and goes again at the next
//! read; until then readers of the Homeserver see the record published before. The client's
//! signed record shows the last signed endpoints. The client can also retain an unsigned
//! member edit when a sibling protocol blocks signing. Paykit keeps no separate copy, and
//! nothing is issued, reserved or released for them, since a public endpoint is reusable.
//!
//! Only an app holding `paykit_request` itself, configured to publish its record
//! ([`pubky_dispatch_client::app::AppConfig::publishes_record`]), publishes public endpoints:
//! a payment to one carries no label, so its proof reaches only the payee's apps holding
//! `paykit_request` (Paykit spec 4, 8.4). An app that loses `paykit_request`, or stops
//! publishing, holds no public endpoints: every record it signs from then on carries none,
//! whichever path signs it (a removal, the upkeep at a receive or an update, or the join),
//! so a removal there withdraws them all. With publishing disabled, the client writes
//! nothing to the Homeserver: withdraw endpoints before disabling it to update that copy. Stale copies remain payable until
//! expiry or until a payer sees the app revoked (Paykit spec 4).
//!
//! **Expiry and renewal.** The default public offer has no Paykit deadline. A host can
//! use [`Paykit::set_public_endpoints`] to set a fixed Unix-millisecond cutoff
//! for all its public endpoints. The signed app record uses the earliest deadline
//! requested by any protocol. Readers also enforce the signer-selected record age
//! limit (90 days by default). Upkeep past half this effective lifetime refreshes
//! the timestamp and preserves a fixed cutoff. Once the cutoff is reached, upkeep
//! withdraws the endpoints. A sibling protocol may still require the record.
//!
//! **Capabilities.** `capabilities.endpoint_identifiers` lists what this app's payment
//! method pays ([`crate::Rail::endpoint_identifiers`]) at an app holding `paykit_pay`, and
//! nothing at one without (Paykit wire 3.2). At the join and at every receive the record is
//! brought to that list when it differs, and
//! [`Paykit::update_own_record`] does so at once. A list the record can't carry, one that
//! would make its `app.put` larger than the Dispatch's cap on a signed operation (Dispatch wire
//! 6.1), is refused the same way wherever it is read: at the join before anything is
//! written, and at a receive, an update or a publication before anything is signed.
//!
//! Security: the record is public by design, readable by anyone on the Homeserver (Paykit
//! spec 4, "What is public"); it goes to no counterparty, so no deny list gates it. Every
//! identifier and payload it carries went through the validated constructors
//! ([`PaymentEndpointIdentifier`], [`PaymentEndpointPayload`]); a payer reading it still
//! checks the signature, the app's standing and the record's lifetime before paying.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use paykit_lib::app_record::{PaykitMember, PROTOCOL_NAME};
use paykit_lib::{PaymentEndpointIdentifier, PaymentEndpointPayload};
use pubky_dispatch_client::app::{
    AppError, AppEvent, ProtocolRecord, Publication, ReceiveReport, RecordExpiry,
    Refusal as ClientRefusal,
};
use pubky_dispatch_client::error::StoreError;
use pubky_dispatch_core::ops::{sign_batch, OpKind};
use pubky_dispatch_core::records::{AppCert, AppRecord, AppRecordBody};
use pubky_dispatch_core::sig::SignedDoc;
use pubky_dispatch_core::signing::Signs;

use crate::error::{PaykitError, Refusal, Result};
use crate::heap::on_heap;
use crate::paykit::Paykit;
use crate::rail::Rail;
use crate::state::key;

/// The most public endpoints the app publishes: a payer's read takes at most this many over
/// all of a payee's apps, so a record with more would never be paid (Paykit spec 4).
pub const MAX_OWN_PUBLIC_ENDPOINTS: usize = crate::app_records::MAX_PUBLIC_ENDPOINTS;

/// The most reads the first edit of the record after a load makes to reach the end of the
/// feed ([`Paykit::read_before_record_edit`]).
const READS_BEFORE_RECORD_EDIT: usize = 4;

impl Paykit {
    /// The public endpoints the app's record holds now, by Payment Endpoint Identifier: the
    /// latest record the app signed, which the Dispatch may not have accepted yet.
    ///
    /// # Errors
    ///
    /// [`Refusal::NotNow`] after a client call that can change the own record ended with
    /// the store unable to tell whether it was applied, until the app is loaded again
    /// ([`Paykit::load`]): the record this handle holds may not be the one stored, and could
    /// show an endpoint already withdrawn. A corrupt store when the record held doesn't
    /// verify or its Paykit member doesn't read.
    pub fn own_public_endpoints(
        &self,
    ) -> Result<BTreeMap<PaymentEndpointIdentifier, PaymentEndpointPayload>> {
        self.own_record_known()?;
        Ok(self.own_member()?.public_endpoints)
    }

    /// Publish `payload` as the app's public endpoint `endpoint`, replacing the one it held
    /// there (module docs). The other public endpoints stay only while the app is eligible
    /// to publish and its existing offer has not reached its cutoff. After a load, the edit
    /// reads the feed to its end first, as [`Paykit::set_public_endpoints`] says.
    ///
    /// # Errors
    ///
    /// As [`Paykit::set_public_endpoints`].
    pub async fn set_public_endpoint(
        &mut self,
        endpoint: PaymentEndpointIdentifier,
        payload: PaymentEndpointPayload,
    ) -> Result<Publication> {
        // A delivery operation for the whole call (Paykit spec 8.1).
        let _delivery = self.delivery_operation();
        on_heap(|| self.edit_public_endpoint(endpoint, Some(payload))).await
    }

    /// Stop publishing the app's public endpoint `endpoint`; one the record doesn't hold is
    /// removed already. A record is still signed when something else of it is owed: the
    /// capabilities the payment method pays changed, or a restored record the Dispatch never
    /// accepted is signed anew ([`Paykit::set_public_endpoints`]). After a load, the removal
    /// waits for a read to the end of the feed as any edit does, and its reads' events reach
    /// the host with the next receive ([`Paykit::set_public_endpoints`]).
    ///
    /// # Errors
    ///
    /// As [`Paykit::set_public_endpoints`].
    pub async fn remove_public_endpoint(
        &mut self,
        endpoint: &PaymentEndpointIdentifier,
    ) -> Result<Publication> {
        // A delivery operation for the whole call (Paykit spec 8.1).
        let _delivery = self.delivery_operation();
        on_heap(|| self.edit_public_endpoint(endpoint.clone(), None)).await
    }

    async fn edit_public_endpoint(
        &mut self,
        endpoint: PaymentEndpointIdentifier,
        payload: Option<PaymentEndpointPayload>,
    ) -> Result<Publication> {
        let desired = on_heap(|| self.publication_for_edit()).await?;
        let member = PaykitMember::from_member(desired.member.as_ref())?;
        let (mut endpoints, expiry) = if Self::cutoff_reached(desired.expiry, self.record_time()) {
            (BTreeMap::new(), RecordExpiry::Never)
        } else {
            (member.public_endpoints, desired.expiry)
        };
        if let Some(payload) = payload {
            endpoints.insert(endpoint, payload);
        } else {
            endpoints.remove(&endpoint);
        }
        on_heap(|| self.offer_endpoints(endpoints, desired, expiry)).await
    }

    /// Offer exactly these public endpoints with an optional fixed cutoff in Unix
    /// milliseconds. An empty map withdraws the offer and clears Paykit's deadline.
    /// Renewal, single-endpoint edits and reopen preserve an existing offer's cutoff.
    /// Other protocols can ask for an earlier deadline for the signed record.
    ///
    /// After a load, the first edit reads the feed to its end before it signs (module docs),
    /// a withdrawal included, since a removal signs the whole record too. The edit makes
    /// these reads itself: while the read is owed, the host calls [`Paykit::receive`] and
    /// makes the edit again later. The refusal lasts while the feed has entries not read yet,
    /// a read stops, or a listing of the app's shared records is still owed or waits for a
    /// scope key. While every read stops, a withdrawal can't go through this handle. The
    /// reads an edit makes hand their events to the host only with the next
    /// [`Paykit::receive`], so the host receives after an edit of the record before it drops
    /// this handle. At an app that doesn't publish its record, or whose certificate lacks
    /// `paykit_request`, the read's upkeep can withdraw every endpoint before an edit that
    /// still offers one is refused, with [`Refusal::ScopeMissing`] when the certificate
    /// lacks `paykit_request`, otherwise with [`Refusal::Usage`]: the host reads
    /// [`Paykit::own_public_endpoints`] to see the result.
    ///
    /// # Errors
    ///
    /// An unavailable first read after restore, a missing selling grant or publication
    /// setting, too many endpoints, a cutoff outside the writable time range, or a
    /// client error. A valid edit waiting for a sibling to renew its record is
    /// reported as [`PaykitError::PublicEndpointChangePending`]. The first edit after a
    /// load reads the feed first (module docs): that read's error, with the edit not saved,
    /// though reads made before it may have done what a receive does; a read stopped for
    /// good, such as by the app's removal, as the client's refusal; or
    /// [`crate::NotNowReason::RecordReadOwed`] when its reads don't reach the end of the
    /// feed, or while the client signs no record until a read settles what the next one builds
    /// on (Dispatch spec 4.2); the host receives, then edits again later, and asks the user
    /// nothing. [`crate::NotNowReason::RecordRenewalRefused`] while the record waits for the
    /// signer's next renewal, the app having refused the last one. The host treats a read's error
    /// returned here as a receive error: it takes the duty events from
    /// [`Paykit::unacknowledged_events`] and acknowledges them only as [`Paykit::receive`]
    /// says for an error.
    pub async fn set_public_endpoints(
        &mut self,
        endpoints: BTreeMap<PaymentEndpointIdentifier, PaymentEndpointPayload>,
        expires_at_ms: Option<u64>,
    ) -> Result<Publication> {
        // A delivery operation for the whole call (Paykit spec 8.1).
        let _delivery = self.delivery_operation();
        on_heap(|| self.replace_public_endpoints(endpoints, expires_at_ms)).await
    }

    async fn replace_public_endpoints(
        &mut self,
        endpoints: BTreeMap<PaymentEndpointIdentifier, PaymentEndpointPayload>,
        expires_at_ms: Option<u64>,
    ) -> Result<Publication> {
        let desired = on_heap(|| self.publication_for_edit()).await?;
        let expiry = expires_at_ms.map_or(RecordExpiry::Never, RecordExpiry::At);
        on_heap(|| self.offer_endpoints(endpoints, desired, expiry)).await
    }

    async fn publication_for_edit(&mut self) -> Result<ProtocolRecord> {
        on_heap(|| self.reads_before_record_edit()).await?;
        // Before this call's ask is kept over a held change's.
        Box::pin(self.held_change_settled()).await?;
        on_heap(|| self.record_for_edit()).await
    }

    /// The record an edit builds on, after the edit's checks of the app's standing, in their
    /// order: Paykit's of the certificate, then the client's refusal of an app stopped,
    /// paused, left or gone.
    async fn record_for_edit(&mut self) -> Result<ProtocolRecord> {
        self.refresh_own()?;
        self.desired_record().await
    }

    /// The reads an edit or an update of the record makes before it signs: a restore's first
    /// read (Dispatch spec 12.4), then those to the end of the feed
    /// ([`Paykit::read_before_record_edit`]).
    ///
    /// # Errors
    ///
    /// Those reads' own; a stopped first read's own cause, as [`Paykit::read_before_record_edit`]
    /// says for the later ones; the record's wait ([`Paykit::record_wait`]) when they end short.
    async fn reads_before_record_edit(&mut self) -> Result<()> {
        self.own_record_known()?;
        on_heap(|| self.make_first_read()).await?;
        if self.first_read_pending() {
            on_heap(|| self.record_for_edit()).await?;
            return Err(self.record_wait());
        }
        on_heap(|| self.first_read_before_writing()).await?;
        on_heap(|| self.read_before_record_edit()).await
    }

    /// Read the feed to its end before the first edit of the record after a load (module
    /// docs): the edit then builds on the newest record of the app's, not on the one this
    /// handle held (Dispatch spec 4.2, Paykit spec 4). The reads' summaries go to the host's
    /// next receive. Nothing is signed here beyond what a receive does, and these reads sign
    /// no record while the read is owed: their upkeep and `accepts` wait for the one that
    /// reaches the end of the feed (`Paykit::read_for_record_edit`). Only these reads hold it
    /// back: the reads `Paykit::first_read_before_writing` makes before them, for a store
    /// still in reconciliation, follow the restore's rule, with `accepts` aligned before the
    /// read and the upkeep after the completed first read (Dispatch spec 12.4).
    ///
    /// # Errors
    ///
    /// A read's error; a stopped read's own cause, as the edit meets it without the read: a
    /// certificate Paykit refuses, then the client's refusal of an app stopped, left or gone;
    /// the record's wait ([`Paykit::record_wait`]) for any other stop, or when the reads don't
    /// reach the end of the feed; [`Refusal::HeldForUser`] when a read left the record held
    /// unknown.
    async fn read_before_record_edit(&mut self) -> Result<()> {
        for _ in 0..READS_BEFORE_RECORD_EDIT {
            if !self.own_record_read_owed {
                break;
            }
            let only_edit_reads =
                self.first_read_summary.is_none() || self.kept_reads_for_record_edit_only;
            self.read_for_record_edit = true;
            let read = Box::pin(self.receive(None)).await;
            // The read takes the mark at its start; a read that returned before that leaves it
            // to no other.
            self.read_for_record_edit = false;
            let summary = read?;
            let stopped = summary.report.stopped;
            let more = summary.report.more;
            self.remember_read(summary);
            self.kept_reads_for_record_edit_only = only_edit_reads;
            if stopped {
                // A stop for good, such as the app's removal, reaches the host as itself, not
                // as a wait.
                on_heap(|| self.record_for_edit()).await?;
                break;
            }
            // A read that leaves nothing more for the next one gets no further when made
            // again in this call.
            if !more {
                break;
            }
        }
        // A record a read left held unknown waits for a load, not for another read.
        self.own_record_known()?;
        if self.own_record_read_owed {
            return Err(self.record_wait());
        }
        Ok(())
    }

    /// Whether the client's read `report` took the feed to its end, as far as the client's
    /// public report and its listing mark show: it neither stopped nor left more for the next
    /// read, it read at least one feed page, and no listing of the collections is still owed
    /// (Dispatch spec 8.2, 8.3). A listing that waits for a scope key keeps the read from
    /// reading the feed, or ends its page walk at the item that owes it. When one protocol's
    /// listing waits while the others can go on, the read walks the feed on for them, Paykit
    /// included, yet reports the same `AppEvent::ListingWaitsForKey` and leaves the listing
    /// owed: the client's report names neither the protocol that waits nor where the walk
    /// ended, so no such read counts. While another protocol of the app waits for a key, the
    /// first edit of the record waits for it too.
    ///
    /// It can't see the client's own proof that a read reached the feed's head under a clean
    /// held cursor (Dispatch spec 8.3), which the client doesn't make public. So a read whose
    /// held cursor is unknown or ahead, or one in which a protocol stays held at an earlier
    /// call it failed while the read goes on for the others, counts as read to its end.
    ///
    /// # Errors
    ///
    /// A store failure.
    pub(crate) async fn read_to_feed_end(&self, report: &ReceiveReport) -> Result<bool> {
        if report.stopped
            || report.more
            || report.held_cursor.is_none()
            || report
                .events
                .iter()
                .any(|event| matches!(event, AppEvent::ListingWaitsForKey))
        {
            return Ok(false);
        }
        Ok(!self.app.listing_owed().await?)
    }

    async fn desired_record(&mut self) -> Result<ProtocolRecord> {
        let read = self.app.protocol_record(PROTOCOL_NAME).await;
        self.note_own_record_write(&read);
        Ok(read?)
    }

    async fn offer_endpoints(
        &mut self,
        endpoints: BTreeMap<PaymentEndpointIdentifier, PaymentEndpointPayload>,
        desired: ProtocolRecord,
        expiry: RecordExpiry,
    ) -> Result<Publication> {
        // Fewer endpoints, none included, are always the app's to publish: an app that lost
        // `paykit_request` or stopped publishing can still clear its held endpoints.
        let held = PaykitMember::from_member(desired.member.as_ref())?;
        let removes_only = endpoints
            .iter()
            .all(|(id, payload)| held.public_endpoints.get(id) == Some(payload));
        if !self.holds("paykit_request") && !removes_only {
            return Err(Refusal::ScopeMissing("paykit_request".into()).into());
        }
        if !removes_only && !self.app.publishes_record() {
            return Err(Refusal::Usage(
                "Paykit spec 4: an app that doesn't publish its record has no public endpoints"
                    .into(),
            )
            .into());
        }
        if endpoints.len() > MAX_OWN_PUBLIC_ENDPOINTS {
            return Err(Refusal::Usage(format!(
                "Paykit spec 4: a payer reads at most {MAX_OWN_PUBLIC_ENDPOINTS} public endpoints"
            ))
            .into());
        }
        let member = self.own_member_with(endpoints);
        on_heap(|| self.put_member(member, desired, expiry))
            .await
            .map_err(|error| self.gate_refusal(error))
    }

    /// Bring the app's record up to date now (module docs), as each receive and the join do:
    /// for a host whose payment method changed what it pays, so the record lists it at once.
    /// When the record held is already up to date, what is owed of it goes instead: its
    /// delivery to the own Dispatch, as after one that failed once the record was kept, and its
    /// Homeserver write ([`pubky_dispatch_client::app::App::publish_record`]).
    ///
    /// Returns where the record stands on the Homeserver after the call, as
    /// [`Paykit::set_public_endpoints`] does: [`Publication::Owed`] when the Homeserver write
    /// failed, which the client retries at the next read or update, or
    /// [`Publication::Unchecked`] when the read that checks the Homeserver copy failed.
    /// [`Publication::AwaitingRecord`] means the client retains a newer record choice
    /// and is waiting for it to settle before repairing the public copy.
    ///
    /// # Errors
    ///
    /// [`Refusal::CertificateRefused`]; [`Refusal::IdentityUnavailable`] while a restore's
    /// first read cannot confirm the own identity; the client's refusal, store failure,
    /// alarm, first-read or delivery error; the record's wait, as
    /// [`Paykit::set_public_endpoints`] says; [`Refusal::NotNow`] after an unknown store
    /// result, until the app is loaded again, as [`Paykit::set_public_endpoints`] says. A
    /// deferred endpoint withdrawal is reported as [`PaykitError::PublicEndpointChangePending`].
    /// A capabilities list the record can't carry leaves the signed record unchanged
    /// (module docs). A delivery that fails stays owed by the client and goes again at the
    /// next read or update. The first update after a load reads the feed first, as
    /// [`Paykit::set_public_endpoints`] says; those reads hand their events to the host only
    /// with the next [`Paykit::receive`], so the host receives after the update before it
    /// drops this handle. A read's error returned here is a receive error to the host, as
    /// [`Paykit::set_public_endpoints`] says.
    pub async fn update_own_record(&mut self) -> Result<Publication> {
        // A delivery operation for the whole call (Paykit spec 8.1).
        let _delivery = self.delivery_operation();
        on_heap(|| self.bring_own_record_up_to_date()).await
    }

    async fn bring_own_record_up_to_date(&mut self) -> Result<Publication> {
        on_heap(|| self.reads_before_record_edit()).await?;
        Box::pin(self.held_change_settled()).await?;
        self.refresh_own()?;
        on_heap(|| self.sign_what_is_owed())
            .await
            .map_err(|error| self.gate_refusal(error))
    }

    async fn sign_what_is_owed(&mut self) -> Result<Publication> {
        on_heap(|| self.settle_held_accepts()).await?;
        match on_heap(|| self.tend_own_record()).await? {
            Tended::Signed(publication) => Ok(publication),
            Tended::Held | Tended::Unchanged(_) => {
                let app = Box::pin(self.signing_app()).await?;
                let published = Box::pin(app.publish_record()).await;
                self.note_own_record_write(&published);
                Ok(published?)
            }
        }
    }

    /// Bring the app's record up to date at a receive (module docs): its capabilities to
    /// what the payment method pays, and a record with public endpoints renewed once less
    /// than half of its lifetime is left. Returns what it did ([`Tended`]): where a record
    /// changed or renewed stands on the Homeserver, or the one held, which went to the client
    /// unchanged; or nothing tried, while the record held may not be the one stored. A
    /// delivery that fails stays owed by the client, which sends it again at a later read.
    /// The client saves an edit before it reads the service time to sign it: when that read
    /// fails, the edit stays saved and this run's later read signs it. A definite failure
    /// before the client saved the edit leaves the record held unchanged, so the next call
    /// finds it differs and puts it again. An unknown
    /// store result holds upkeep until the app is loaded again ([`Paykit::load`]).
    ///
    /// # Errors
    ///
    /// The client's refusal, store failure, alarm or delivery error; the refusal of a
    /// capabilities list the resolved record cannot carry (Dispatch wire 6.1).
    pub(crate) async fn tend_own_record(&mut self) -> Result<Tended> {
        // Nothing is signed while the record this handle holds may not be the one stored:
        // the next load reads it again (`own_record_known`).
        if self.own_record_unknown {
            return Ok(Tended::Held);
        }
        let desired = on_heap(|| self.desired_record()).await?;
        let held = PaykitMember::from_member(desired.member.as_ref())?;
        // The cutoff and half-life checks share one observation, even if the host clock
        // rolls back before the client signs the renewed record.
        let now = self.record_time();
        let endpoints = if Self::cutoff_reached(desired.expiry, now) {
            BTreeMap::new()
        } else {
            held.public_endpoints.clone()
        };
        let wanted = self.own_member_with(endpoints);
        let expiry = if wanted.public_endpoints.is_empty() {
            RecordExpiry::Never
        } else {
            desired.expiry
        };
        if desired.pending || wanted != held || expiry != desired.expiry {
            return on_heap(|| self.put_member(wanted, desired, expiry))
                .await
                .map(Tended::Signed);
        }
        if !held.public_endpoints.is_empty() && self.renewal_due(now)? {
            let app = Box::pin(self.signing_app()).await?;
            let renewed = match expiry {
                RecordExpiry::Never => app.renew_record(PROTOCOL_NAME, None).await,
                RecordExpiry::At(at) => app.renew_record(PROTOCOL_NAME, Some(at)).await,
                RecordExpiry::Lifetime(ms) => {
                    app.renew_record_with_lifetime(PROTOCOL_NAME, Some(ms))
                        .await
                }
                _ => {
                    return Err(Refusal::Usage(UNKNOWN_EXPIRY_POLICY.into()).into());
                }
            };
            self.note_own_record_write(&renewed);
            return Ok(Tended::Signed(renewed?));
        }
        // Nothing in Paykit's member changed: let the client resolve any base after a load
        // and deliver or publish the newest record without overwriting another device's member
        // with a pre-load copy (Dispatch spec 4.2).
        let result = Box::pin(self.signing_app()).await?.update_accepts().await;
        self.note_own_record_write(&result);
        Ok(Tended::Unchanged(result?))
    }

    /// The upkeep at a receive ([`Paykit::tend_own_record`]), held to its own outcome: the
    /// record is the app's public description (Paykit spec 4), which no incoming message, record
    /// write or payment of this receive depends on, so a failure that is only the publisher's
    /// own leaves the record owed for the next receive or [`Paykit::update_own_record`], and the
    /// receive goes on. Returns that failure's reason for [`crate::ReceiveSummary`].
    ///
    /// The steps after the upkeep act under the app's standing as the read left it: its
    /// certificate, the newest own `identity.json` and a recovery notice. The client can change
    /// that standing within the upkeep and still fail it: a delivery whose answer names a later
    /// generation reads the newer `identity.json` (Dispatch wire 7.1), and a conflict with a later
    /// record of this app takes its renewal before fetching the scope keys (Dispatch spec 3.5).
    /// A failure after such a change ends the receive, as any failure did before, whatever it
    /// is ([`upkeep_outcome`]).
    ///
    /// # Errors
    ///
    /// Every failure [`own_record_left_owed`] doesn't name, and any failure after the upkeep
    /// changed the app's standing. While the store can't tell whether the last write of the
    /// record was applied, the upkeep isn't tried and the record is reported owed until the
    /// app is loaded again.
    pub(crate) async fn tend_own_record_at_receive(&mut self) -> Result<Option<String>> {
        let before = self.own_standing();
        // A held change is told before anything of the record is signed
        // ([`Paykit::held_change_settled`]), and the held accepted kinds are worked out again.
        // A failure of either is the upkeep's.
        if let Err(error) = Box::pin(self.held_change_settled()).await {
            return upkeep_outcome(error, &before, &self.own_standing());
        }
        if let Err(error) = on_heap(|| self.settle_held_accepts()).await {
            return upkeep_outcome(error, &before, &self.own_standing());
        }
        if let Err(error) = on_heap(|| self.ack_record_edits_held()).await {
            return upkeep_outcome(error, &before, &self.own_standing());
        }
        match on_heap(|| self.tend_own_record()).await {
            // Nothing is signed while the record this handle holds may not be the one stored,
            // so the record isn't brought up to date until the app is loaded again.
            Ok(Tended::Held) => Ok(Some(OWED_UNTIL_LOADED.to_string())),
            Ok(Tended::Signed(publication) | Tended::Unchanged(publication)) => {
                Ok(publication_owed(&publication).map(str::to_string))
            }
            Err(error) => upkeep_outcome(error, &before, &self.own_standing()),
        }
    }

    /// The one gate of every call that signs or publishes the app's record for Paykit
    /// ([`Paykit::signing_app`]): a change of Paykit's member the client holds aside is told
    /// to the host and cleared first ([`Paykit::settle_held_endpoint_change`]). Each open
    /// tries that once, and a failure there leaves the app open with the gate shut: every
    /// later call that would sign tries it again, and is refused with
    /// [`crate::NotNowReason::EndpointChangeUntold`] while it fails, so the change is never
    /// signed and what the user asked of it is never written over before it is told
    /// (Paykit spec 4, "Changes saved and not yet signed"). A receive and a listing of the
    /// records try it before they read too, since a read can sign the record
    /// ([`Paykit::held_change_settled_before_read`]).
    ///
    /// # Errors
    ///
    /// While the held change can't be told and cleared: an alarm, a pause or a store failure as
    /// itself, [`Refusal::HeldForUser`] while the store couldn't tell whether a write of the
    /// record was applied, and [`Refusal::NotNow`] for any other failure.
    pub(crate) async fn held_change_settled(&mut self) -> Result<()> {
        self.tell_held_change().await.map_err(untold_refusal)
    }

    /// The gate before a receive reaches the own Dispatch ([`Paykit::receive`]), and before
    /// each listing of the records (`Paykit::list_records`, and the discovery of the Private
    /// Payment List records): a held change is told first, as before a signing
    /// ([`Paykit::held_change_settled`]). A read can take a renewed certificate, and the
    /// client then signs Paykit's member inside that call and can't decline it (Dispatch
    /// spec 3.2, 4.2; `PaykitProtocol::member_for`), so a change held aside would be written
    /// over before it is told (Paykit spec 4, "Changes saved and not yet signed"). The
    /// telling is local and needs no read, so a restore's first read waits for it too.
    ///
    /// Security: when the client refuses the app as stopped on an alarm, left or gone, the
    /// read goes on with the change untold. This rests on the pinned client refusing the
    /// telling's local calls for as long as the handle is open, on its read and identity
    /// refresh refusing an app stopped or left, and reporting a gone one as stopped, and on
    /// its listings refusing all three, without asking the service, so no certificate is
    /// taken. Paykit gates the reads that take a certificate in the ordinary course: a
    /// receive's reads, its listings and the flush of a held message. Any other request to
    /// the own Dispatch can still take one while a change is untold, when its answer shows
    /// the identity moved or isn't hosted there and the client then reads the identity
    /// document. Examples are the refresh of the deny and allow lists before a send or a
    /// flush, the identity refresh before a payment and the one for a loss report, reads of
    /// the own directory during sends, the calls of a provider move or a provider loss, and
    /// any call a host makes through [`Paykit::app_mut`]. A call that makes a receive's read
    /// or a listing on its way, such as [`Paykit::reconcile`], [`Paykit::propose_allowance`]
    /// or a block that makes a restore's first read, tries the telling first and can end on
    /// it. What the client signs under a renewal after a load or a restore is in the doc of
    /// the `PaykitProtocol::member_for` callback (Dispatch spec 4.2).
    ///
    /// # Errors
    ///
    /// As [`Paykit::held_change_settled`], but for the client's refusal of a stopped app.
    pub(crate) async fn held_change_settled_before_read(&mut self) -> Result<()> {
        match self.tell_held_change().await {
            Err(PaykitError::Client(AppError::Refused(
                ClientRefusal::Stopped | ClientRefusal::Left | ClientRefusal::Gone,
            ))) => Ok(()),
            told => told.map_err(untold_refusal),
        }
    }

    /// Tell and clear a held change once per handle ([`Paykit::settle_held_endpoint_change`]),
    /// with the failure as it is.
    async fn tell_held_change(&mut self) -> Result<()> {
        if self.held_change_untold {
            on_heap(|| self.settle_held_endpoint_change()).await?;
            self.held_change_untold = false;
        }
        Ok(())
    }

    /// The client, for a call that signs or publishes the app's record, once the gate is
    /// open ([`Paykit::held_change_settled`]). Every such call of Paykit's goes through here.
    ///
    /// # Errors
    ///
    /// As [`Paykit::held_change_settled`].
    pub(crate) async fn signing_app(&mut self) -> Result<&mut pubky_dispatch_client::app::App> {
        Box::pin(self.held_change_settled()).await?;
        Ok(&mut self.app)
    }

    /// Try the gate at an open ([`Paykit::held_change_settled`]): the app opens whether or
    /// not the held change could be told, and a later call that would sign tries again.
    pub(crate) async fn settle_held_change_at_open(&mut self) {
        // A failure keeps the gate shut, which is what it means here.
        let _ = Box::pin(self.held_change_settled()).await;
    }

    /// Tell the host of a change of Paykit's member the client holds aside, and clear it,
    /// signing nothing (Paykit spec 4, "Changes saved and not yet signed"; Dispatch spec 4.2):
    /// a later run of the app or a restore holds aside a change the client saved and didn't
    /// sign, and Paykit never signs it, a withdrawal included. The host is told which public
    /// endpoints the change would have withdrawn, offered, or given a new payload
    /// ([`crate::NoticeKind::PublicEndpointChangeNotPublished`]), from what the change asked
    /// ([`EndpointChange`]) when the held change has the endpoints that ask names. Without
    /// such an ask, the held endpoints are classed against the record signed now only when
    /// the last ask was made on that same record; otherwise that record may have moved past
    /// the change, as after a restore in place, and the change is told naming no endpoint
    /// when its endpoints differ from the ones signed. A held change of only the
    /// capabilities, deadline or renewal is told to no one; the upkeep works it out again. A
    /// held change that doesn't read is told as its ask names, or naming no endpoint. An ask
    /// with no held change behind it is a change neither signed nor held, such as one a
    /// restore left behind as unreadable: it is told as asked, unless this run will still
    /// sign it, or the record signed already has its endpoints.
    ///
    /// With nothing held and nothing asked there is nothing to tell, and the gate opens
    /// whatever the record signed holds, one whose Paykit member doesn't read included.
    ///
    /// The notice goes first, at the key of its telling ([`telling_id`]), then the clear, then
    /// the ask: a failure or a crash between them tells the same change again, at the same
    /// key, and never loses it. A notice the host acknowledged before the clear is kept,
    /// acknowledged, until the clear, so the change is shown once. Local only, so it needs no
    /// read: it runs at each open.
    ///
    /// # Errors
    ///
    /// A store failure, an alarm, a record this handle may not hold as stored, or a record
    /// held that doesn't verify.
    pub(crate) async fn settle_held_endpoint_change(&mut self) -> Result<()> {
        self.own_record_known()?;
        // The held member's endpoints; `Some(None)` for a held change that doesn't read.
        let held = match self.app.held_record_edit(PROTOCOL_NAME).await {
            Ok(None) => None,
            Ok(Some(edit)) => Some(
                PaykitMember::from_member(edit.member.as_ref())
                    .ok()
                    .map(|member| member.public_endpoints),
            ),
            Err(AppError::InvalidData(_)) => Some(None),
            Err(error) => return Err(error.into()),
        };
        // An ask that doesn't read names nothing.
        let asked = match self.local_get::<EndpointChange>(key::ENDPOINT_CHANGE).await {
            Ok(asked) => asked,
            Err(error) if error.is_corrupt_state() => None,
            Err(error) => return Err(error),
        };
        // Nothing held and nothing asked: nothing to tell, whatever the record holds.
        if held.is_none() && asked.is_none() {
            self.forget_told_endpoint_changes().await;
            return Ok(());
        }
        // The endpoints of the record signed now; `None` when its Paykit member doesn't
        // read, which a change is then told against naming no endpoint, or as asked.
        let signed = self.own_member().ok().map(|member| member.public_endpoints);
        let signed_digest = signed.as_ref().map(endpoints_digest);
        let told = match &held {
            None => {
                let Some(asked) = asked else {
                    return Ok(());
                };
                // This run's own change, which its next read signs.
                if on_heap(|| self.desired_record()).await?.pending {
                    return Ok(());
                }
                // Told when it asked anything of the endpoints and isn't signed already, as
                // when a crash came between the signing and the ask's delete.
                (!asked.classes.is_empty() && Some(asked.endpoints) != signed_digest)
                    .then(|| telling(asked.base, asked.endpoints, Some(asked.classes)))
            }
            Some(Some(endpoints)) => {
                let digest = endpoints_digest(endpoints);
                match (asked, &signed) {
                    // The ask of this very change: told as asked, or not at all when it asked
                    // nothing of the endpoints.
                    (Some(asked), _) if asked.endpoints == digest => (!asked.classes.is_empty())
                        .then(|| telling(asked.base, digest, Some(asked.classes))),
                    // An ask made on the record signed now, but not for this change, as after
                    // a crash between a later ask and its save: this change's classes against
                    // that record.
                    (Some(asked), Some(signed)) if Some(asked.base) == signed_digest => {
                        let classes = EndpointClasses::between(signed, endpoints);
                        (!classes.is_empty()).then(|| telling(asked.base, digest, Some(classes)))
                    }
                    // No ask to go by, and the record signed may have moved since the change
                    // was made, as after a restore in place, or doesn't read: told naming no
                    // endpoint when the endpoints differ, for the host to show the ones signed.
                    _ => (Some(digest) != signed_digest)
                        .then(|| telling(signed_digest.unwrap_or([0; 32]), digest, None)),
                }
            }
            // An ask is this change's only when made on the record signed now; an older one
            // could name an endpoint offered since.
            Some(None) => Some(match asked {
                Some(asked) if !asked.classes.is_empty() && Some(asked.base) == signed_digest => {
                    telling(asked.base, asked.endpoints, Some(asked.classes))
                }
                _ => telling(signed_digest.unwrap_or([0; 32]), [0; 32], None),
            }),
        };
        if let Some((telling, classes)) = told {
            self.endpoint_change_not_published(telling, classes).await?;
        }
        if held.is_some() {
            self.app.clear_held_record_edit(PROTOCOL_NAME).await?;
        }
        self.local_delete(key::ENDPOINT_CHANGE).await?;
        self.forget_told_endpoint_changes().await;
        Ok(())
    }

    /// Delete the notices of endpoint changes the host acknowledged while their change was
    /// still held: told and cleared now, none of them is told again
    /// ([`Paykit::acknowledge_notice`]). Kept ones hide nothing and show nothing, so one this
    /// can't delete now is deleted at a later settling.
    async fn forget_told_endpoint_changes(&mut self) {
        let Ok(told) = self
            .local_scan::<crate::notices::KeptNotice>(key::ENDPOINT_CHANGE_NOTICES)
            .await
        else {
            return;
        };
        for (id, notice) in told {
            if notice.acknowledged {
                let key = format!("{}{id}", key::ENDPOINT_CHANGE_NOTICES);
                if self.local_delete(&key).await.is_err() {
                    return;
                }
            }
        }
    }

    /// Work out again the change of the record's accepted kinds the client holds aside, from
    /// every protocol's registration, once the restore's first read is complete (Paykit spec
    /// 4, "Changes saved and not yet signed"), then clear the held change only once the
    /// recomputed accepts are written and acknowledge the client's `RecordEditsHeld` duty for
    /// Paykit. Recomputing before clearing ensures a crash or failure between the two never
    /// loses another protocol's registration change. It signs, so it passes the gate
    /// ([`Paykit::signing_app`]).
    ///
    /// # Errors
    ///
    /// A store failure, an alarm, the gate's refusal, or any error from updating the record's
    /// accepted kinds.
    pub(crate) async fn settle_held_accepts(&mut self) -> Result<()> {
        if self.own_record_unknown || self.require_first_read().is_err() {
            return Ok(());
        }
        match self.app.held_accepts().await {
            Ok(None) => {}
            Ok(Some(_)) | Err(AppError::InvalidData(_)) => {
                let updated = Box::pin(self.signing_app()).await?.update_accepts().await;
                self.note_own_record_write(&updated);
                updated?;
                Box::pin(self.signing_app())
                    .await?
                    .clear_held_accepts()
                    .await?;
            }
            Err(error) => return Err(error.into()),
        }
        Ok(())
    }

    /// Acknowledge for Paykit the client's `RecordEditsHeld` duties, once nothing is held for
    /// it ([`Paykit::settle_held_endpoint_change`], [`Paykit::settle_held_accepts`]).
    async fn ack_record_edits_held(&mut self) -> Result<()> {
        let ids: Vec<_> = self
            .app
            .pending_duty_events()
            .await?
            .into_iter()
            .filter(|duty| {
                matches!(
                    duty.event,
                    pubky_dispatch_client::app::AppEvent::RecordEditsHeld { .. }
                ) && duty.owners.iter().any(|owner| owner == PROTOCOL_NAME)
            })
            .filter_map(|duty| duty.event.id())
            .collect();
        for id in ids {
            on_heap(|| self.ack_taken(id)).await?;
        }
        Ok(())
    }

    /// The app's standing the steps after the upkeep act under ([`OwnStanding`]).
    fn own_standing(&self) -> OwnStanding {
        OwnStanding {
            cert: self.app.cert().hash(),
            identity: self.app.own_identity().hash(),
            recovery: self.app.recovery_required().map(|notice| notice.generation),
        }
    }

    fn record_time(&self) -> u64 {
        self.now().max(self.app.highest_service_time().unwrap_or(0))
    }

    fn cutoff_reached(expiry: RecordExpiry, now: u64) -> bool {
        matches!(expiry, RecordExpiry::At(at) if now >= at)
    }

    /// The Paykit member every path that signs the app's own record puts, with `endpoints`
    /// as the public endpoints wanted: the capabilities this app's payment method pays, and
    /// no public endpoints at all once the app doesn't publish them, without
    /// `paykit_request` or not publishing its record (Paykit spec 4, Paykit wire 3.2).
    fn own_member_with(
        &self,
        endpoints: BTreeMap<PaymentEndpointIdentifier, PaymentEndpointPayload>,
    ) -> PaykitMember {
        let publishes = holds_public_endpoints(self.app.cert(), self.app.publishes_record());
        let endpoint_identifiers = self.capability_snapshot.clone().unwrap_or_else(|| {
            capabilities_for(self.rail.as_ref(), holds_capabilities(self.app.cert()))
        });
        PaykitMember {
            endpoint_identifiers,
            public_endpoints: if publishes {
                endpoints
            } else {
                BTreeMap::new()
            },
        }
    }

    /// The Paykit member of the record the app holds, empty when it has none.
    fn own_member(&self) -> Result<PaykitMember> {
        let record = AppRecord::verify(self.app.record(), &self.identity())
            .map_err(|_| PaykitError::corrupt())?;
        PaykitMember::read(&record).map_err(|_| PaykitError::corrupt())
    }

    async fn put_member(
        &mut self,
        member: PaykitMember,
        desired: ProtocolRecord,
        expiry: RecordExpiry,
    ) -> Result<Publication> {
        let expiry = if member.public_endpoints.is_empty() {
            RecordExpiry::Never
        } else {
            expiry
        };
        let previous = PaykitMember::from_member(desired.member.as_ref())?;
        let value = if previous == member {
            desired.member
        } else {
            (member != PaykitMember::default()).then(|| member.to_member())
        };
        // The gate before this change's ask is kept over a held change's.
        Box::pin(self.held_change_settled()).await?;
        // What this change asks, against the record signed now, is kept before the client is
        // asked to save it: only to tell the host exactly what a held change was.
        let signed = self.own_member()?.public_endpoints;
        let earlier = match self.local_get::<EndpointChange>(key::ENDPOINT_CHANGE).await {
            Ok(earlier) => earlier,
            Err(error) if error.is_corrupt_state() => None,
            Err(error) => return Err(error),
        };
        let asked = EndpointChange {
            endpoints: endpoints_digest(&member.public_endpoints),
            base: endpoints_digest(&signed),
            classes: EndpointClasses::between(&signed, &member.public_endpoints),
        };
        self.local_put(key::ENDPOINT_CHANGE, &asked).await?;
        let result = Box::pin(self.signing_app())
            .await?
            .set_protocol_member_with_expiry(PROTOCOL_NAME, value.clone(), expiry)
            .await;
        self.note_own_record_write(&result);
        if let Err(error) = &result {
            // A change the client didn't save leaves the change it holds, if any, with its
            // own ask. One it can't tell of keeps this ask: the next load reads it again.
            // If the follow-up read also fails after a definite pre-save client refusal,
            // drop this unsaved ask so a future open never tells a refused change as not
            // published (Paykit spec 4, "Changes saved and not yet signed").
            let rollback = match on_heap(|| self.desired_record()).await {
                Ok(kept) => {
                    let saved = kept.pending && kept.member == value && kept.expiry == expiry;
                    if saved && matches!(error, AppError::Refused(_)) {
                        return Err(PaykitError::PublicEndpointChangePending(error.clone()));
                    }
                    !saved && !self.own_record_unknown
                }
                Err(_) => !self.own_record_unknown && setter_failed_before_save(error),
            };
            if rollback {
                let _ = match &earlier {
                    Some(earlier) => self.local_put(key::ENDPOINT_CHANGE, earlier).await,
                    None => self.local_delete(key::ENDPOINT_CHANGE).await,
                };
            }
        }
        let publication = result?;
        // Signed: no change of this run is left to tell.
        self.local_delete(key::ENDPOINT_CHANGE).await?;
        Ok(publication)
    }

    /// After a client call that can change the own record (a write of it, a delivery, or a
    /// read that takes another device's record or a renewal) ends with the store unable to
    /// tell whether it was applied, the record this handle holds may not be the one stored:
    /// note it, so no edit builds on it until the app is loaded again.
    pub(crate) fn note_own_record_write<T>(&mut self, result: &std::result::Result<T, AppError>) {
        if matches!(result, Err(AppError::Store(StoreError::Unknown))) {
            self.own_record_unknown = true;
        }
    }

    /// Refuse an edit of the own record while the record this handle holds may not be the one
    /// stored ([`Paykit::set_public_endpoints`]).
    fn own_record_known(&self) -> Result<()> {
        if self.own_record_unknown {
            return Err(Refusal::HeldForUser(crate::HeldForUserReason::ReloadRequired).into());
        }
        Ok(())
    }

    /// Whether less than half of the held record's trusted lifetime is left on the device
    /// clock or the highest verified service time (module docs).
    fn renewal_due(&self, now: u64) -> Result<bool> {
        let record = AppRecord::verify(self.app.record(), &self.identity())
            .map_err(|_| PaykitError::corrupt())?;
        let max_age_s = self.app.own_identity().record_max_age_ms() / 1000;
        let updated = record.updated_at();
        let lifetime = record.trusted_until(max_age_s).saturating_sub(updated);
        Ok(now > updated.saturating_add(lifetime / 2))
    }
}

/// The gate's refusal for a held change that couldn't be told ([`Paykit::held_change_settled`]).
/// An alarm, a pause, a store failure and a reload the store asks for reach the caller as
/// themselves, as at every other step, and a receive ends on them; only another failure is
/// this wait.
fn untold_refusal(error: PaykitError) -> PaykitError {
    match error {
        error @ (PaykitError::Client(
            AppError::Alarm(_) | AppError::Store(_) | AppError::Refused(ClientRefusal::Paused),
        )
        | PaykitError::Refused(Refusal::HeldForUser(_))) => error,
        _ => Refusal::NotNow(crate::NotNowReason::EndpointChangeUntold).into(),
    }
}

impl Paykit {
    /// What a change or an update of the app's record waits for (Dispatch spec 4.2, 12.4): the
    /// signer's next renewal when the app refused the last one, which no read ends, or else a
    /// later read. It holds the record alone, and the user has nothing to answer.
    fn record_wait(&self) -> PaykitError {
        Refusal::NotNow(if self.app.record_waits_for_renewal() {
            crate::NotNowReason::RecordRenewalRefused
        } else {
            crate::NotNowReason::RecordReadOwed
        })
        .into()
    }

    /// The failure of a step that signs or publishes the record, for the host that asked for
    /// it: the client's refusal for now, which names its cause only in text, as the wait it is
    /// ([`Paykit::record_wait`]), and any other as itself. Only for those steps: a read made
    /// before them keeps its own error.
    fn gate_refusal(&self, error: PaykitError) -> PaykitError {
        match error {
            PaykitError::Client(AppError::Refused(ClientRefusal::NotNow(_))) => self.record_wait(),
            error => error,
        }
    }
}

/// Whether a client error from `set_protocol_member_with_expiry` can only occur before the
/// client saves the edit to local storage (Dispatch spec 4.2, Paykit spec 4).
fn setter_failed_before_save(error: &AppError) -> bool {
    matches!(
        error,
        AppError::Refused(
            ClientRefusal::Stopped
                | ClientRefusal::Left
                | ClientRefusal::Gone
                | ClientRefusal::NotJoined
                | ClientRefusal::RecoveryRequired { .. }
                | ClientRefusal::Paused
                | ClientRefusal::NotNow(_)
        )
    )
}

/// Whether an app under `cert` holds public endpoints: one holding `paykit_request` that
/// publishes its record (module docs). The one rule every path that builds the own member
/// follows, the renewal's included ([`member_under`]).
pub(crate) fn holds_public_endpoints(cert: &AppCert, publishes_record: bool) -> bool {
    publishes_record
        && paykit_lib::scopes::holds(cert.scopes(), &paykit_lib::scopes::PaykitScope::Request)
}

/// Whether an app under `cert` lists capabilities: one holding `paykit_pay` (Paykit wire
/// 3.2).
pub(crate) fn holds_capabilities(cert: &AppCert) -> bool {
    paykit_lib::scopes::holds(cert.scopes(), &paykit_lib::scopes::PaykitScope::Pay)
}

/// The public endpoints a change of the record would withdraw, offer, or give a new
/// payload, by Payment Endpoint Identifier, against the record signed (Paykit spec 4,
/// "Changes saved and not yet signed").
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EndpointClasses {
    pub(crate) withdrawn: BTreeSet<String>,
    pub(crate) offered: BTreeSet<String>,
    pub(crate) changed: BTreeSet<String>,
}

impl EndpointClasses {
    /// The classes of a change from the `signed` endpoints to the `wanted` ones.
    pub(crate) fn between(
        signed: &BTreeMap<PaymentEndpointIdentifier, PaymentEndpointPayload>,
        wanted: &BTreeMap<PaymentEndpointIdentifier, PaymentEndpointPayload>,
    ) -> Self {
        let ids = |ids: &mut dyn Iterator<Item = &PaymentEndpointIdentifier>| {
            ids.map(|id| id.as_str().to_owned()).collect()
        };
        Self {
            withdrawn: ids(&mut signed.keys().filter(|id| !wanted.contains_key(*id))),
            offered: ids(&mut wanted.keys().filter(|id| !signed.contains_key(*id))),
            changed: ids(&mut wanted
                .iter()
                .filter(|(id, payload)| signed.get(*id).is_some_and(|held| held != *payload))
                .map(|(id, _)| id)),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.withdrawn.is_empty() && self.offered.is_empty() && self.changed.is_empty()
    }

    /// Whether every identifier reads (Paykit wire 1.4): a stored one that doesn't is a
    /// corrupt store.
    pub(crate) fn reads(&self) -> bool {
        [&self.withdrawn, &self.offered, &self.changed]
            .into_iter()
            .flatten()
            .all(|id| PaymentEndpointIdentifier::new(id).is_ok())
    }
}

/// What the last change of Paykit's member asked of the public endpoints, as the client was
/// asked to save it: the digest of the endpoints it asked for ([`endpoints_digest`]), the
/// digest of the endpoints of the record signed then (`base`), and its classes against that
/// record, empty for a change of only the capabilities or the deadline (Paykit spec 4,
/// "Changes saved and not yet signed"). Kept before the client is asked to save the change,
/// and put back as it was when the client saved nothing, so it always describes the change
/// the client holds; read only to tell the host exactly what a held change was, never to
/// sign. Gone once the change is signed or told.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EndpointChange {
    #[serde(with = "pubky_dispatch_core::enc::serde_b64")]
    pub(crate) endpoints: [u8; 32],
    #[serde(with = "pubky_dispatch_core::enc::serde_b64")]
    pub(crate) base: [u8; 32],
    pub(crate) classes: EndpointClasses,
}

/// A telling of a held change ([`Paykit::settle_held_endpoint_change`]): the digest of the
/// endpoints it was told against (`base`), the digest of the endpoints the change asked
/// (`target`), and its classes, if known. Its notice keeps all three, and its key is their
/// ID ([`telling_id`]), so a restore binds each notice to its key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Telling {
    #[serde(with = "pubky_dispatch_core::enc::serde_b64")]
    pub(crate) base: [u8; 32],
    #[serde(with = "pubky_dispatch_core::enc::serde_b64")]
    pub(crate) target: [u8; 32],
}

/// The ID of the telling against `base` of a change asking `target`, with `classes`: two
/// tellings share an ID only when they tell the same, so the same telling tried again is
/// the same notice, and no telling is lost under another's. Empty classes count as none,
/// as a notice keeps them.
pub(crate) fn telling_id(
    base: &[u8; 32],
    target: &[u8; 32],
    classes: Option<&EndpointClasses>,
) -> [u8; 32] {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(base);
    bytes.extend_from_slice(target);
    match classes.filter(|classes| !classes.is_empty()) {
        None => bytes.push(0),
        Some(classes) => {
            bytes.push(1);
            for list in [&classes.withdrawn, &classes.offered, &classes.changed] {
                bytes.extend_from_slice(&(list.len() as u64).to_be_bytes());
                for id in list {
                    bytes.extend_from_slice(&(id.len() as u64).to_be_bytes());
                    bytes.extend_from_slice(id.as_bytes());
                }
            }
        }
    }
    pubky_dispatch_core::enc::hash(&bytes)
}

/// The telling against `base` of a change asking `target`, with `classes`.
fn telling(
    base: [u8; 32],
    target: [u8; 32],
    classes: Option<EndpointClasses>,
) -> (Telling, Option<EndpointClasses>) {
    (Telling { base, target }, classes)
}

/// The digest of a set of public endpoints, each identifier and payload length-prefixed in
/// identifier order: two sets have one digest only when they are the same.
pub(crate) fn endpoints_digest(
    endpoints: &BTreeMap<PaymentEndpointIdentifier, PaymentEndpointPayload>,
) -> [u8; 32] {
    let mut bytes = Vec::new();
    for (id, payload) in endpoints {
        for part in [id.as_str(), payload.as_str()] {
            bytes.extend_from_slice(&(part.len() as u64).to_be_bytes());
            bytes.extend_from_slice(part.as_bytes());
        }
    }
    pubky_dispatch_core::enc::hash(&bytes)
}

/// Paykit's member of the record signed under `cert`, a renewal the app takes, and its
/// expiry ask, from `member` and `ask`, the ones the record has now (Paykit spec, "What this pin adopts",
/// "Renewing a certificate"): the public endpoints go when the app under `cert` holds none
/// ([`holds_public_endpoints`]), the capabilities when it lists none
/// ([`holds_capabilities`]), and the ask is for no expiry once no public endpoint is left.
/// Everything else of the member stays as it is, fields this version doesn't read included,
/// and a member with nothing left is removed. Otherwise the member and its ask are unchanged.
pub(crate) fn member_under(
    member: Option<&serde_json::Map<String, serde_json::Value>>,
    ask: RecordExpiry,
    cert: &AppCert,
    publishes_record: Option<bool>,
) -> (
    Option<serde_json::Map<String, serde_json::Value>>,
    RecordExpiry,
) {
    // No member: no ask either, so an ask left over can't keep a later record from signing.
    let Some(member) = member else {
        return (None, RecordExpiry::Never);
    };
    let mut out = member.clone();
    // Public endpoints stay only when Paykit knows the app publishes its record; outside
    // Paykit without the publishing setting, fail closed and strip them (Paykit spec 4).
    if !holds_public_endpoints(cert, publishes_record.unwrap_or(false)) {
        out.remove("public_endpoints");
    }
    if !holds_capabilities(cert) {
        out.remove("capabilities");
    }
    // Endpoints are left only as a non-empty object; anything else holds none.
    let endpoints_left = matches!(
        out.get("public_endpoints"),
        Some(serde_json::Value::Object(endpoints)) if !endpoints.is_empty()
    );
    // A retained member keeps the protocol's own cutoff through certificate renewal.
    // An app with no Paykit deadline leaves the other protocols' requests to the client.
    let ask = if endpoints_left {
        ask
    } else {
        RecordExpiry::Never
    };
    if out.is_empty() {
        return (None, RecordExpiry::Never);
    }
    (Some(out), ask)
}

/// The sorted, distinct identifiers the method pays under this certificate (Paykit wire 3.2).
pub(crate) fn capabilities_for(rail: &dyn Rail, pays: bool) -> Vec<PaymentEndpointIdentifier> {
    if !pays {
        return Vec::new();
    }
    let mut ids = rail.endpoint_identifiers();
    ids.sort();
    ids.dedup();
    ids
}

/// Check the first capabilities against the approved generation and the initial
/// record's null deadline before joining. Later changes are checked by the Dispatch
/// client against the resolved record, including the other protocols' actual members.
///
/// # Errors
///
/// A client usage refusal if the initial app record cannot fit in an `app.put`.
pub(crate) fn check_join_capabilities(
    mut body: AppRecordBody,
    ids: &[PaymentEndpointIdentifier],
    generation: u64,
) -> Result<()> {
    let refused = |error: pubky_dispatch_core::Error| {
        PaykitError::from(AppError::from(pubky_dispatch_client::app::Refusal::Usage(
            format!("the app record: {error}"),
        )))
    };
    if !ids.is_empty() {
        let member = PaykitMember {
            endpoint_identifiers: ids.to_vec(),
            public_endpoints: BTreeMap::new(),
        };
        body.protocols
            .insert(PROTOCOL_NAME.to_owned(), member.to_member());
    }
    let record = SignedDoc::from_parts(&body.to_json().map_err(refused)?, &[0; 64]);
    sign_batch(
        &Measure(body.signing_key),
        &body.identity,
        Some(body.app_id),
        generation,
        [0; 16],
        vec![(Vec::new(), OpKind::AppPut { record })],
    )
    .map_err(refused)?;
    Ok(())
}

/// A writer that only measures what it signs: the app's signing key as its public key, and
/// a placeholder of a signature's length for each signature.
struct Measure([u8; 32]);

impl Signs for Measure {
    fn public_key(&self) -> [u8; 32] {
        self.0
    }

    fn sign_fields(&self, _label: &str, _fields: &[&[u8]]) -> [u8; 64] {
        [0; 64]
    }
}

/// The reason [`Paykit::tend_own_record`] gives a record expiry policy this version doesn't
/// know.
const UNKNOWN_EXPIRY_POLICY: &str = "unknown Dispatch app-record expiry policy";

/// What the steps of a receive after the app record's upkeep act under: the app's
/// certificate, the newest own `identity.json` (its generation, version and listed apps among
/// it) and the recovery notice held, if any (Dispatch spec 3.6, 12.4).
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct OwnStanding {
    cert: [u8; 32],
    identity: [u8; 32],
    recovery: Option<u64>,
}

/// The outcome of a receive's upkeep that failed with `error`, the app's standing `before` and
/// `after` it: the reason the record is owed when the failure is the publisher's own
/// ([`own_record_left_owed`]) and the standing is unchanged, else `error`, which ends the
/// receive.
pub(crate) fn upkeep_outcome(
    error: PaykitError,
    before: &OwnStanding,
    after: &OwnStanding,
) -> Result<Option<String>> {
    if before != after {
        return Err(error);
    }
    own_record_left_owed(&error)
        .map(|reason| Some(reason.to_string()))
        .ok_or(error)
}

/// What the app record's upkeep did ([`Paykit::tend_own_record`]).
pub(crate) enum Tended {
    /// Nothing tried: the store couldn't tell whether the last write of the record was
    /// applied, so the record held may not be the one stored.
    Held,
    /// The record was signed anew, changed or renewed: where it stands on the Homeserver.
    Signed(Publication),
    /// The record held went to the client unchanged: where its copy stands on the Homeserver.
    Unchanged(Publication),
}

/// Why the record is owed when the Dispatch holds it and its Homeserver write failed
/// ([`Paykit::tend_own_record_at_receive`]). Shown to hosts as it is.
/// Why the app record's public copy on the Homeserver is owed, where the record stands as
/// `publication` after the upkeep (Dispatch spec 4.2); `None` where no copy is owed. Shown to
/// hosts as it is.
fn publication_owed(publication: &Publication) -> Option<&'static str> {
    match publication {
        // The Dispatch holds the record and its Homeserver write failed: the client writes it
        // again at a later read.
        Publication::Owed { .. } => Some(
            "the app record's copy on the Homeserver couldn't be written; it is written again \
             at a later receive",
        ),
        // The copy is missing and the app shares its keys with other devices, or a restore's
        // first read hasn't happened yet: nothing is written until a read shows the app
        // current (Dispatch spec 4.2).
        Publication::AwaitingRead => Some(
            "the app record's copy on the Homeserver waits for a read: a missing copy is \
             written back once the dispatch shows the app current, and after a restore nothing \
             is written before the first receive",
        ),
        // The Dispatch has accepted no record of the app yet, as after a provider loss or a
        // restore from a backup that carries none: nothing is published until it does.
        Publication::NothingAccepted => Some(
            "the dispatch has accepted no app record yet; its copy on the Homeserver is \
             written once it does",
        ),
        // A newer record choice of the app's own is unresolved, and the accepted copy is
        // repaired only once it settles.
        Publication::AwaitingRecord => Some(
            "the app record's copy on the Homeserver waits for a newer change of the record to \
             settle",
        ),
        // The app doesn't publish its record: no copy is ever owed.
        Publication::NotPublishing
        // The Homeserver holds the newest record the Dispatch accepted.
        | Publication::Published
        // The Homeserver holds a later record of the app than the Dispatch accepted, which
        // nothing writes over.
        | Publication::Superseded
        // Nothing is owed as far as the client knows; only its check of the copy failed,
        // and it checks again at the next read.
        | Publication::Unchecked { .. } => None,
        // A state this version doesn't know: told, so the host doesn't take the copy as
        // published.
        _ => Some("the app record's copy on the Homeserver is in a state this version doesn't know"),
    }
}

/// Why the record is owed while the store can't tell whether the last write of it was
/// applied ([`Paykit::tend_own_record_at_receive`]). Shown to hosts as it is.
pub(crate) const OWED_UNTIL_LOADED: &str =
    "the app record isn't updated until the app is loaded again: \
     the store couldn't tell whether its last write of the record was applied";

/// Why a failure of the app record's upkeep leaves the record owed without ending a receive
/// ([`Paykit::tend_own_record_at_receive`]); `None` for any other failure, which ends it, as
/// every failure there did before.
///
/// An allow-list, so the receive goes on past an upkeep failure only when every later step
/// would take the same failure as one to try again later:
/// - the Dispatch client's `Usage` refusal of the update itself, a candidate or an `app.put` it
///   can't sign, a list of what the payment method pays that the record can't carry among
///   them (Dispatch wire 6.1), and the edit the client keeps pending for it: refused before
///   anything reached the Dispatch, it says nothing of the Dispatch's answer to the later steps;
/// - an expiry policy this version doesn't know;
/// - a change held aside that can't be told yet, which shuts the gate of every signing
///   ([`Paykit::held_change_settled`]) and is tried again at the next receive;
/// - an own Dispatch that doesn't answer now, by the very rule the later steps use to tell a
///   write to try again from one refused ([`crate::pay::dispatch_unavailable`]);
/// - the Dispatch client's `NotNow` refusal, which a later write takes as waiting
///   ([`crate::stored::submitted`]). Among them is the client's gate on its own record: after a
///   restore while a read leaves the record the Dispatch holds unread as the base, and while
///   the own `identity.json` lists a renewal the app refused, no record is signed or sent
///   (Dispatch spec 4.2). It holds every upkeep until a read settles it, and the client
///   exposes no way to tell it from its other `NotNow` refusals but the text, which is never
///   read here. A refusal that came with a change of the app's standing still ends the
///   receive ([`upkeep_outcome`]).
///
/// Everything else ends the receive: a wallet-wide stop, any other refusal or answer of the
/// Dispatch, the store, an alarm, a held record or member that doesn't read.
///
/// Security: the reason is fixed text, shown to hosts as it is. It never carries the error's
/// own text, which can hold a service's answer; an update of the record made on its own
/// returns the error itself.
pub(crate) fn own_record_left_owed(error: &PaykitError) -> Option<&'static str> {
    let client = match error {
        PaykitError::Client(client) | PaykitError::PublicEndpointChangePending(client) => client,
        PaykitError::Refused(Refusal::NotNow(crate::NotNowReason::EndpointChangeUntold)) => {
            return Some(
                "a change of the public endpoints saved earlier and not signed couldn't be told \
                 to the host yet; the app record isn't signed until it is, which is tried again \
                 at the next receive",
            );
        }
        PaykitError::Refused(Refusal::Usage(reason)) if reason == UNKNOWN_EXPIRY_POLICY => {
            return Some(
                "the app record has an expiry policy this version doesn't know; a newer \
                 version brings it up to date",
            );
        }
        _ => return None,
    };
    match client.unkept() {
        AppError::Refused(ClientRefusal::Usage(_)) => Some(
            "the app record's update was refused as one the record can't carry; it is tried \
             again at the next receive",
        ),
        AppError::Refused(ClientRefusal::NotNow(_)) => Some(
            "the dispatch client refused the app record's update for now, for instance while \
             a read after a restore leaves the record the dispatch holds unread or the own \
             identity.json lists a renewal the app refused; it is tried again at the next \
             receive",
        ),
        _ if crate::pay::dispatch_unavailable(client) => Some(
            "the own dispatch didn't answer for the app record's update; it is tried again at \
             the next receive",
        ),
        _ => None,
    }
}
#[cfg(test)]
mod gate_tests {
    /// Each call of Paykit's that holds one of `needles`, by file, with the code before it,
    /// outside the tests and the comments.
    fn calls_of(needles: &[&str]) -> Vec<(String, String)> {
        fn walk(dir: &std::path::Path, needles: &[&str], out: &mut Vec<(String, String)>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(&path, needles, out);
                } else if path.extension().is_some_and(|ext| ext == "rs") {
                    let text = std::fs::read_to_string(&path).unwrap();
                    let code: String = text
                        .split("\n#[cfg(test)]")
                        .next()
                        .unwrap_or_default()
                        .lines()
                        .filter(|line| !line.trim_start().starts_with("//"))
                        .collect::<Vec<_>>()
                        .join("\n");
                    let name = path.file_name().unwrap().to_string_lossy().into_owned();
                    for needle in needles {
                        for (at, _) in code.match_indices(needle) {
                            out.push((name.clone(), code[..at].to_owned()));
                        }
                    }
                }
            }
        }
        let mut out = Vec::new();
        walk(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
            needles,
            &mut out,
        );
        out
    }

    #[test]
    fn test_own_record_every_signing_call_passes_the_held_change_gate() {
        // Every call of Paykit's that signs or publishes the app's record goes through
        // `Paykit::signing_app`, so a change held aside is told before anything is signed
        // (Paykit spec 4, "Changes saved and not yet signed"). A new call fails this test
        // until it goes through the gate and is counted here.
        // The calls that sign or publish the app's record.
        let calls = calls_of(&[
            ".set_protocol_member",
            ".renew_record",
            ".update_accepts()",
            ".publish_record()",
        ]);
        let mut counts = std::collections::BTreeMap::new();
        for (file, before) in &calls {
            *counts.entry(file.clone()).or_insert(0) += 1;
            let code: String = before.chars().filter(|c| !c.is_whitespace()).collect();
            // The client it is called on comes straight from the gate, or from a binding the
            // gate gave in the same function.
            let function = code.rfind("fn").map_or("", |at| &code[at..]);
            let from_gate = |text: &str| {
                text.starts_with("Box::pin(self.signing_app()).await?")
                    || text.starts_with("matchBox::pin(self.signing_app()).await{Ok(app)=>app,")
            };
            let gated = code.ends_with("Box::pin(self.signing_app()).await?")
                || (code.ends_with("app")
                    && ["letapp="].iter().any(|binding| {
                        function
                            .rfind(binding)
                            .is_some_and(|at| from_gate(&function[at + binding.len()..]))
                    }));
            assert!(
                gated,
                "{file}: a signing call whose client doesn't come from the gate"
            );
        }
        // The gate itself: the client goes out only once a held change is settled.
        let text = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/own_record.rs"),
        )
        .unwrap();
        let code: String = text.chars().filter(|c| !c.is_whitespace()).collect();
        let gate = code
            .split("asyncfnsigning_app(&mutself)->Result<&mutpubky_dispatch_client::app::App>{")
            .nth(1)
            .and_then(|rest| rest.split("Ok(&mutself.app)").next())
            .unwrap_or_default();
        assert_eq!(
            gate, "Box::pin(self.held_change_settled()).await?;",
            "the gate hands out the client only after the held change is settled"
        );
        let expected = std::collections::BTreeMap::from([
            ("extensions.rs".to_owned(), 1),
            ("own_record.rs".to_owned(), 7),
        ]);
        assert_eq!(counts, expected);
    }

    #[test]
    fn test_own_record_every_read_that_can_take_a_certificate_tells_a_held_change_first() {
        // The client signs Paykit's member when a read takes a renewal or adopts a
        // certificate (`PaykitProtocol::member_for`), so a receive tells a held change before
        // its first step that reaches the own Dispatch, and a listing of the records before
        // it lists (`Paykit::held_change_settled_before_read`). Each such read in a file
        // outside `UNGATED` has the telling earlier in its function. The identity refreshes
        // and the steps of the sends in `UNGATED` are not gated. `sends.rs` has three of
        // those: the step of a contact's look-up, which asks the own Dispatch for nothing,
        // the step of the messages to them, and the one that tries again a message held back
        // for a service time. Its other two are the receive's read, in a production and in a
        // test build. This pins the calls named below: each one is counted per file, so a
        // new call of one of them fails this test until it is placed. Other requests that can
        // take a certificate, such as the lists refresh before a send, are not checked here
        // (`Paykit::held_change_settled_before_read`).
        const GATE: &str = "self.held_change_settled_before_read()";
        const UNGATED: [&str; 3] = ["pay.rs", "reports.rs", "sends.rs"];
        const REACHES_DISPATCH: [&str; 4] = [
            ".refresh_own_identity(",
            "self.align_accepts()",
            "self.refresh_lists_when_due()",
            "self.send_own_blocks_again()",
        ];
        let mut counts = std::collections::BTreeMap::new();
        let mut after_gate = std::collections::BTreeSet::new();
        for (file, before) in calls_of(&[
            "self.read_feed(",
            "self.app.receive(",
            ".receive_and_look_up(",
            "self.app.peer_step(",
            ".refresh_identity(",
            ".refresh_own_identity(",
            ".read_claim_and_identity(",
            ".claim_and_own_identity(",
            ".list_collection(",
            ".list_collections(",
            ".flush_message(",
        ]) {
            *counts.entry(file.clone()).or_insert(0) += 1;
            if UNGATED.contains(&file.as_str()) {
                continue;
            }
            let code: String = before.chars().filter(|c| !c.is_whitespace()).collect();
            let function = code.rfind("asyncfn").map_or("", |at| &code[at..]);
            let gate = function.find(GATE);
            assert!(gate.is_some(), "{file}: a read with no telling before it");
            for step in REACHES_DISPATCH {
                if let Some(at) = function.find(step) {
                    assert!(
                        Some(at) > gate,
                        "{file}: `{step}` reaches the Dispatch before the held change is told"
                    );
                    after_gate.insert(step);
                }
            }
        }
        // The receive's read comes after every one of those steps, each still by its name.
        assert_eq!(after_gate.len(), REACHES_DISPATCH.len());
        let expected = std::collections::BTreeMap::from([
            ("hold.rs".to_owned(), 1),
            ("paykit.rs".to_owned(), 2),
            ("pay.rs".to_owned(), 2),
            ("publish.rs".to_owned(), 1),
            ("reports.rs".to_owned(), 3),
            ("sends.rs".to_owned(), 5),
        ]);
        assert_eq!(counts, expected);
    }

    #[test]
    fn test_own_record_member_for_is_the_one_signing_path_outside_the_gate() {
        // The client signs Paykit's member without the gate in one place only: the renewal
        // callback, which it must call to take a renewal and which can't refuse. It is given
        // only the member signed and this run's changes, never a held one, so a held change
        // has no effect on what it signs (`PaykitProtocol::member_for`). A second callback
        // that builds Paykit's member fails this test until it is shown safe the same way.
        let mut callbacks = Vec::new();
        fn walk(dir: &std::path::Path, out: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(&path, out);
                } else if path.extension().is_some_and(|ext| ext == "rs") {
                    let text = std::fs::read_to_string(&path).unwrap();
                    let code = text.split("\n#[cfg(test)]").next().unwrap_or_default();
                    let name = path.file_name().unwrap().to_string_lossy().into_owned();
                    for needle in ["fn member_for(", "member_under("] {
                        for _ in code.match_indices(needle) {
                            out.push(format!("{name}: {needle}"));
                        }
                    }
                }
            }
        }
        walk(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
            &mut callbacks,
        );
        callbacks.sort();
        assert_eq!(
            callbacks,
            [
                "own_record.rs: member_under(",
                "protocol.rs: fn member_for(",
                "protocol.rs: member_under(",
            ],
            "the renewal callback is the one signing of Paykit's member outside the gate: it \
             must take a renewal and can't refuse, and is safe only while it is given no held \
             change"
        );
    }
}

#[cfg(test)]
mod renewal_tests {
    use pubky_dispatch_client::app::Protocol;
    use serde_json::json;

    use super::*;
    use crate::testkit::{object, Party};

    fn cert(scopes: &[&str]) -> AppCert {
        Party::new("bob", "shop", scopes).record(&[]).cert().clone()
    }

    #[test]
    fn test_member_under_without_a_member_asks_for_no_expiry() {
        let cert = cert(&["paykit_request", "paykit_pay"]);
        assert_eq!(
            member_under(None, RecordExpiry::At(5_000), &cert, Some(true)),
            (None, RecordExpiry::Never)
        );
    }

    #[test]
    fn test_member_under_endpoints_only_as_a_non_empty_object() {
        let cert = cert(&["paykit_request", "paykit_pay"]);
        for value in [json!([]), json!({}), json!(null), json!("lno1")] {
            let member = object(json!({ "public_endpoints": value, "note": 1 }));
            let (_, ask) = member_under(Some(&member), RecordExpiry::At(5_000), &cert, Some(true));
            assert_eq!(ask, RecordExpiry::Never, "{member:?}");
        }
        let member = object(json!({ "public_endpoints": { "btc-lightning-bolt12": "lno1" } }));
        assert_eq!(
            member_under(Some(&member), RecordExpiry::At(5_000), &cert, Some(true)),
            (Some(member.clone()), RecordExpiry::At(5_000))
        );
        // Public endpoints can have no Paykit deadline.
        assert_eq!(
            member_under(Some(&member), RecordExpiry::Never, &cert, Some(true)).1,
            RecordExpiry::Never
        );
    }

    #[test]
    fn test_member_for_of_a_host_built_protocol_strips_endpoints_until_publishing_known() {
        let cert = cert(&["paykit_request", "paykit_pay"]);
        let member = object(json!({ "public_endpoints": { "btc-lightning-bolt12": "lno1" } }));
        let ask = RecordExpiry::At(5_000);
        // Without the publishing setting, fail closed and strip public endpoints (Paykit spec 4).
        let protocol = crate::protocol::PaykitProtocol::new();
        assert_eq!(
            protocol.member_for(Some(&member), ask, &cert),
            (None, RecordExpiry::Never)
        );
        // Once told the app publishes, endpoints covered by its scopes stay.
        protocol.set_publishes_record(true);
        assert_eq!(
            protocol.member_for(Some(&member), ask, &cert),
            (Some(member.clone()), ask)
        );
        // Told it doesn't, the endpoints go.
        assert_eq!(
            member_under(Some(&member), ask, &cert, Some(false)),
            (None, RecordExpiry::Never)
        );
    }

    #[test]
    fn test_setter_failed_before_save_matches_pre_save_refusals_only() {
        for pre_save in [
            ClientRefusal::Stopped,
            ClientRefusal::Left,
            ClientRefusal::Gone,
            ClientRefusal::NotJoined,
            ClientRefusal::RecoveryRequired { generation: 2 },
            ClientRefusal::Paused,
            ClientRefusal::NotNow("record gate".into()),
        ] {
            assert!(setter_failed_before_save(&AppError::Refused(pre_save)));
        }
        for not_guaranteed_pre_save in [
            AppError::Refused(ClientRefusal::Usage("sibling expired".into())),
            AppError::Store(StoreError::Unavailable),
            AppError::Store(StoreError::Unknown),
        ] {
            assert!(!setter_failed_before_save(&not_guaranteed_pre_save));
        }
    }
}

#[cfg(test)]
mod upkeep_tests {
    use pubky_dispatch_client::error::{ClientError, TransportError};
    use pubky_dispatch_core::http::{not_hosted_current, ErrorCode};

    use super::*;
    use crate::pay::dispatch_unavailable;

    fn owed(error: AppError) -> bool {
        own_record_left_owed(&PaykitError::Client(error)).is_some()
    }

    /// The Dispatch's answer `code`, with `current`.
    fn answered(code: ErrorCode, current: serde_json::Value) -> AppError {
        AppError::Dispatch(ClientError::Dispatch {
            status: code.status(),
            code,
            message: String::new(),
            current,
            known_version: None,
            retry_after: None,
            head_present: false,
        })
    }

    /// An answer with `status` and a code the client doesn't know.
    fn unknown_code(status: u16) -> ClientError {
        ClientError::UnknownCode {
            status,
            code: "a_later_code".into(),
            retry_after: None,
        }
    }

    fn kept(error: AppError) -> AppError {
        AppError::Kept {
            batch_id: [7; 16],
            error: Box::new(error),
        }
    }

    fn standing(cert: u8, identity: u8, recovery: Option<u64>) -> OwnStanding {
        OwnStanding {
            cert: [cert; 32],
            identity: [identity; 32],
            recovery,
        }
    }

    /// The gate's invariant over every answer of the dispatch: the receive goes on past an
    /// upkeep failure only when a later step would try the same failure again later
    /// ([`dispatch_unavailable`]), kept or not, and under a pending edit too.
    #[test]
    fn test_own_record_left_owed_only_where_later_steps_try_again() {
        for code in ErrorCode::ALL {
            // No wildcard: a code the Dispatch adds fails to build here until it is classified.
            let try_again = match code {
                ErrorCode::Unavailable | ErrorCode::Staged => true,
                ErrorCode::BadRequest
                | ErrorCode::BadSignature
                | ErrorCode::StaleTimestamp
                | ErrorCode::NotAdmitted
                | ErrorCode::PermissionMissing
                | ErrorCode::NotCurrent
                | ErrorCode::CertExpired
                | ErrorCode::NotFound
                | ErrorCode::Conflict
                | ErrorCode::StaleEpoch
                | ErrorCode::StaleGeneration
                | ErrorCode::StaleKey
                | ErrorCode::StaleIdentity
                | ErrorCode::IdentityNeeded
                | ErrorCode::Moved
                | ErrorCode::TooLarge
                | ErrorCode::RateLimited
                | ErrorCode::QuotaExceeded
                | ErrorCode::RecoveryRequired => false,
            };
            for current in [serde_json::Value::Null, not_hosted_current()] {
                let answer = answered(code, current);
                assert_eq!(dispatch_unavailable(&answer), try_again, "{code:?}");
                assert_eq!(owed(answer.clone()), try_again, "{code:?}");
                assert_eq!(owed(kept(answer.clone())), try_again, "{code:?} kept");
                assert_eq!(
                    own_record_left_owed(&PaykitError::PublicEndpointChangePending(answer))
                        .is_some(),
                    try_again,
                    "{code:?} pending"
                );
            }
        }
    }

    /// The invariant over the client's other failures of a call to the dispatch.
    #[test]
    fn test_own_record_left_owed_follows_the_later_steps_for_every_client_failure() {
        for (error, try_again) in [
            (ClientError::Transport(TransportError::Timeout), true),
            (ClientError::BadServiceSignature { status: 503 }, true),
            (ClientError::BadServiceSignature { status: 401 }, false),
            (ClientError::OwnRecoveryRequired { generation: 1 }, false),
            (ClientError::DisplayReadPending, false),
            (ClientError::StaleAnswer { server_time_ms: 1 }, false),
            (
                ClientError::BodyUnread {
                    status: 429,
                    code: ErrorCode::RateLimited,
                    retry_after: None,
                },
                false,
            ),
            // A code the client doesn't know, by its status (Dispatch wire 7.6): as `503`, as
            // `429`, and a refusal.
            (unknown_code(503), true),
            (unknown_code(408), true),
            (unknown_code(429), false),
            (unknown_code(403), false),
            (ClientError::BodyOverCap { cap: 1 }, false),
            (ClientError::Unpinned, false),
            (ClientError::InvalidResponse("member".into()), false),
            (ClientError::Usage("call".into()), false),
            (
                ClientError::Chain(pubky_dispatch_core::chain::ChainError::Malformed(
                    "stub".into(),
                )),
                false,
            ),
            (
                ClientError::Core(pubky_dispatch_core::Error::Invalid("document".into())),
                false,
            ),
        ] {
            let error = AppError::Dispatch(error);
            assert_eq!(dispatch_unavailable(&error), try_again, "{error:?}");
            assert_eq!(owed(error.clone()), try_again, "{error:?}");
            assert_eq!(owed(kept(error.clone())), try_again, "{error:?} kept");
        }
        for (error, try_again) in [
            (AppError::Transport(TransportError::Timeout), true),
            (AppError::NotAnsweringAsAccount { since_ms: 1 }, true),
            (AppError::Store(StoreError::Unknown), false),
            (AppError::InvalidData("kept batch".into()), false),
        ] {
            assert_eq!(dispatch_unavailable(&error), try_again, "{error:?}");
            assert_eq!(owed(error.clone()), try_again, "{error:?}");
        }
    }

    #[test]
    fn test_own_record_left_owed_takes_the_clients_usage_refusal() {
        let usage = || AppError::Refused(ClientRefusal::Usage("too large".into()));
        assert!(owed(usage()));
        // Kept, as the client keeps a batch it couldn't settle.
        assert!(owed(kept(usage())));
        // An edit the client keeps pending for the refusal is owed as the refusal is.
        assert!(own_record_left_owed(&PaykitError::PublicEndpointChangePending(usage())).is_some());
        for refusal in [
            ClientRefusal::Stopped,
            ClientRefusal::NotJoined,
            ClientRefusal::RecoveryRequired { generation: 1 },
        ] {
            assert!(!owed(AppError::Refused(refusal.clone())), "{refusal:?}");
        }
    }

    /// The client's `NotNow`, its gate on the own record among them (Dispatch spec 4.2): a
    /// later write waits on it ([`crate::stored::submitted`]), so the record is owed and the
    /// receive goes on, unless it came with a change of the app's standing, a later
    /// generation's identity.json taken among them.
    #[test]
    fn test_own_record_left_owed_takes_the_clients_not_now() {
        let not_now = || AppError::Refused(ClientRefusal::NotNow("record gate".into()));
        assert!(owed(not_now()));
        assert!(owed(kept(not_now())));
        assert!(
            own_record_left_owed(&PaykitError::PublicEndpointChangePending(not_now())).is_some()
        );
        let before = standing(1, 1, None);
        assert!(upkeep_outcome(not_now().into(), &before, &before)
            .unwrap()
            .is_some());
        assert!(upkeep_outcome(not_now().into(), &before, &standing(1, 2, None)).is_err());
    }

    #[test]
    fn test_own_record_left_owed_takes_only_the_unknown_expiry_policy() {
        assert!(
            own_record_left_owed(&Refusal::Usage(UNKNOWN_EXPIRY_POLICY.into()).into()).is_some()
        );
        for refused in [
            Refusal::Usage("load the app again".into()),
            Refusal::NotNow(crate::NotNowReason::CallAgain("load the app again")),
            Refusal::IdentityUnavailable("first read".into()),
        ] {
            assert_eq!(
                own_record_left_owed(&refused.clone().into()),
                None,
                "{refused:?}"
            );
        }
        assert_eq!(own_record_left_owed(&PaykitError::corrupt()), None);
    }

    #[test]
    fn test_own_record_publication_owed_for_every_state_that_leaves_the_copy_owed() {
        let failed = || TransportError::Timeout;
        for (publication, owed) in [
            (Publication::Owed { error: failed() }, true),
            (Publication::AwaitingRead, true),
            (Publication::NothingAccepted, true),
            (Publication::AwaitingRecord, true),
            (Publication::NotPublishing, false),
            (Publication::Published, false),
            (Publication::Superseded, false),
            (Publication::Unchecked { error: failed() }, false),
        ] {
            assert_eq!(
                publication_owed(&publication).is_some(),
                owed,
                "{publication:?}"
            );
        }
    }

    #[test]
    fn test_own_record_upkeep_outcome_ends_the_receive_once_the_standing_moved() {
        let owed = || PaykitError::Client(AppError::Transport(TransportError::Timeout));
        let before = standing(1, 1, None);
        assert!(upkeep_outcome(owed(), &before, &standing(1, 1, None))
            .unwrap()
            .is_some());
        // A renewal taken, a newer identity.json, a recovery notice: the failure ends the
        // receive, whatever it is.
        for after in [
            standing(2, 1, None),
            standing(1, 2, None),
            standing(1, 1, Some(2)),
        ] {
            assert!(
                upkeep_outcome(owed(), &before, &after).is_err(),
                "{after:?}"
            );
        }
    }
}
