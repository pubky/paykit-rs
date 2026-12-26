//! A payee's fresh settlement decision and the bucket write that goes with its receipt
//! (Paykit spec 6 and 8.1 step 4, Paykit wire 5.7).

use paykit_lib::collections::Collection;
use paykit_lib::derive::{mark_settlement_tag, occurrence_tag, settlement_bucket, settlement_tag};
use paykit_lib::records::{
    CreditDecision, CurrentBucket, OccurrenceKind, RecordBinding, SeenMarks, SettlementBucket,
};
use pubky_dispatch_client::app::{
    AppError, KeptReason, OpBatch, RecordRead, RecordTarget, SharedRecord,
};
use pubky_dispatch_client::client::Submitted;
use pubky_dispatch_client::ClientError;
use pubky_dispatch_core::http::ErrorCode;
use pubky_dispatch_core::ops::{Condition, RecordVersion};

use crate::activity::ActivityTarget;
use crate::error::{Refusal, Result};
use crate::notices::SettlementSubject;
use crate::paykit::Paykit;

/// A bucket write, or the checked current write for an explicitly confirmed unmarked
/// credit. The condition belongs to the read that supplied the decision.
pub(crate) struct SettlementWrite {
    number: u16,
    payer: [u8; 32],
    target: RecordTarget,
    conditions: Vec<Condition>,
    bucket: Option<SettlementBucket>,
    /// The occurrence credited, which decides whether a full bucket is told
    /// ([`Paykit::bucket_full_notice`]).
    kind: OccurrenceKind,
}

pub(crate) struct CreditConsent {
    pub(crate) loss: Option<crate::LossBoundary>,
    pub(crate) uncertain: bool,
    pub(crate) maybe_credited: bool,
    pub(crate) unmarked: bool,
}

impl CreditConsent {
    /// A loss can account for the disappearance only when this bucket's latest verified
    /// physical application precedes it. A cooperative move preserves that application.
    fn permits_lost_bucket(&self, latest_application: Option<u64>) -> bool {
        self.loss
            .zip(latest_application)
            .is_some_and(|(loss, generation)| generation < loss.generation())
            && (!self.uncertain || self.maybe_credited)
    }
}

pub(crate) enum SettlementCredit {
    SameOccurrence,
    AlreadyCredited,
    Write(Box<SettlementWrite>),
    /// A payment without a request whose credit can't be made with its mark now: nothing is
    /// credited and nothing raised, as it is never credited by hand (Paykit spec 8.1 step 4).
    Uncredited,
}

/// The kind of occurrence a payment of the record bound as `binding` is credited to.
pub(crate) fn occurrence_kind(binding: &RecordBinding) -> OccurrenceKind {
    match binding {
        RecordBinding::Request { .. } => OccurrenceKind::OneTimeRequest,
        RecordBinding::Period { .. } => OccurrenceKind::BillingPeriod,
        RecordBinding::Unrequested => OccurrenceKind::PaymentWithoutRequest,
    }
}

/// A record accepted as the current value of a settlement bucket.
pub(crate) fn readable(record: &SharedRecord) -> bool {
    taken(record) && !record.divergent
}

/// A record whose content is the Dispatch's current write, whether or not its view is
/// divergent.
pub(crate) fn taken(record: &SharedRecord) -> bool {
    !record.flagged
        && !record.not_taken
        && !record.different_write_at_held_version
        && !record.doubtful
}

impl Paykit {
    /// The marks of bucket `number` this app has seen, with those of its copy of the bucket's
    /// current write (Paykit wire 5.7, Reading): what it knows without reading the Dispatch.
    async fn known_marks(&self, number: u16, key: &[u8; 32]) -> Result<SeenMarks> {
        let mut seen = self.seen_settlement_marks(number, key).await?;
        if let Some(record) = self
            .app
            .shared_record(key)
            .await?
            .filter(|record| record.policy == Collection::Settlements.fixed_policy())
        {
            if let Some(bucket) = record.content.value().and_then(|json| {
                SettlementBucket::bind(json, number, &self.identity(), self.app.naming_key(), key)
                    .ok()
            }) {
                seen.add(&bucket)?;
            }
        }
        Ok(seen)
    }

    /// Whether a mark this app has seen credits the settlement `id` to the occurrence of `kind`
    /// at `activity`, read from its own copy (Paykit wire 5.7, Reading).
    pub(crate) async fn marked_as_credited(
        &self,
        id: &[u8],
        kind: OccurrenceKind,
        activity: &ActivityTarget,
    ) -> Result<bool> {
        let naming = self.app.naming_key();
        let tag = settlement_tag(naming, id);
        let number = settlement_bucket(&tag);
        let key = self
            .app
            .record_key(&crate::settlement_marks::target(number))?;
        let occurrence = occurrence_tag(naming, &activity.natural_key);
        let seen = self.known_marks(number, &key).await?;
        Ok(seen.marks().iter().any(|mark| {
            mark.settlement == mark_settlement_tag(&tag) && mark.names(kind, &occurrence)
        }))
    }

    /// Whether the settlement `id` is credited to the Billing Period at `activity`, by the marks
    /// this app has seen, or else by its bucket read now. `None` while that read shows nothing of
    /// the bucket's current write.
    pub(crate) async fn credited_to_period(
        &mut self,
        id: &[u8],
        activity: &ActivityTarget,
    ) -> Result<Option<bool>> {
        let kind = OccurrenceKind::BillingPeriod;
        if self.marked_as_credited(id, kind, activity).await? {
            return Ok(Some(true));
        }
        let number = settlement_bucket(&settlement_tag(self.app.naming_key(), id));
        let target = crate::settlement_marks::target(number);
        let key = self.app.record_key(&target)?;
        let read = self.read_settlement_bucket(number, &target, &key).await?;
        let shown = match &read {
            RecordRead::Fresh(bucket) => readable(bucket) && bucket.content.value().is_some(),
            RecordRead::Kept { reason, .. } => matches!(reason, KeptReason::NotFound),
            _ => false,
        };
        let credited = self.marked_as_credited(id, kind, activity).await?;
        Ok((credited || shown).then_some(credited))
    }

    /// Whether the settlement `id` is marked as credited to the occurrence of `kind` at `activity`
    /// in its bucket at the Dispatch, in the write this app holds and trusts. A mark the app only
    /// remembers doesn't count, nor one in a copy of the bucket from before a provider loss: the
    /// service may lack it, and then no other own app finds it.
    pub(crate) async fn marked_at_the_dispatch(
        &self,
        id: &[u8],
        kind: OccurrenceKind,
        activity: &ActivityTarget,
    ) -> Result<bool> {
        let naming = self.app.naming_key();
        let tag = settlement_tag(naming, id);
        let number = settlement_bucket(&tag);
        let target = crate::settlement_marks::target(number);
        let key = self.app.record_key(&target)?;
        if !self.is_at_the_dispatch(&key).await? {
            return Ok(false);
        }
        let held = self.app.shared_record(&key).await?;
        let bucket = held
            .as_ref()
            .filter(|held| readable(held) && held.policy == target.collection.policy)
            .and_then(|held| held.content.value())
            .and_then(|json| {
                SettlementBucket::bind(json, number, &self.identity(), naming, &key).ok()
            });
        let occurrence = occurrence_tag(naming, &activity.natural_key);
        Ok(bucket
            .as_ref()
            .and_then(|bucket| bucket.find(&mark_settlement_tag(&tag)))
            .is_some_and(|mark| mark.names(kind, &occurrence)))
    }

    /// Decide the credit of the settlement `id`, paid at the verified time `paid_at`, to the
    /// occurrence of `activity`, from a fresh read of its bucket.
    pub(crate) async fn settlement_credit(
        &mut self,
        id: &[u8],
        paid_at: u64,
        activity: &ActivityTarget,
        payer: [u8; 32],
        binding: RecordBinding,
        consent: CreditConsent,
    ) -> Result<SettlementCredit> {
        let tag = settlement_tag(self.app.naming_key(), id);
        let number = settlement_bucket(&tag);
        let target = crate::settlement_marks::target(number);
        let key = self.app.record_key(&target)?;
        let read = self.read_settlement_bucket(number, &target, &key).await?;
        // After the read, so the marks of the write it took count as seen, also those of a
        // divergent bucket: a settlement marked anywhere is credited, whatever the user
        // confirms (Paykit spec 8.1 step 4; Paykit wire 5.7, Reading).
        let seen = self.known_marks(number, &key).await?;
        // The version the read gave is that of the write it showed, also one this app refused:
        // its copy names it (Dispatch spec 8.2).
        let held = match &read {
            RecordRead::Fresh(record) => Some(record),
            RecordRead::Kept {
                record: Some(record),
                reason: KeptReason::Refused,
            } if record.flagged || record.not_taken => Some(record),
            _ => None,
        };
        let current = match &read {
            RecordRead::Fresh(record)
                if readable(record) && record.policy == Collection::Settlements.fixed_policy() =>
            {
                match record.content.value() {
                    Some(json) => CurrentBucket::Opened {
                        json,
                        key: &record.key,
                    },
                    None => CurrentBucket::Unopened,
                }
            }
            RecordRead::Fresh(_) => CurrentBucket::Unopened,
            RecordRead::Kept {
                reason: KeptReason::NotFound,
                ..
            } => CurrentBucket::Absent,
            // Retained marks still apply when the service cannot supply the current write.
            _ => CurrentBucket::Unopened,
        };
        let kind = occurrence_kind(&binding);
        let occurrence = occurrence_tag(self.app.naming_key(), &activity.natural_key);
        // The mark's day is that of the credit, or of the payment where the method dates it
        // later, so it is never before either (Paykit wire 5.7).
        let dated = paid_at.max(self.service_time().unwrap_or(0));
        let decide = |current| {
            SettlementBucket::decide_credit(
                &tag,
                kind,
                occurrence,
                dated,
                &self.identity(),
                self.app.naming_key(),
                current,
                &seen,
            )
        };
        let mut decision = decide(current)?;
        if decision == CreditDecision::Lost {
            let latest_application = self.latest_settlement_application(number).await?;
            if consent.permits_lost_bucket(latest_application) {
                decision = decide(CurrentBucket::AbsentAfterLoss)?;
            }
        }
        // Its user has been shown that the settlement may be credited already: over a divergent
        // bucket the credit writes its mark into the current write, with every mark seen, and
        // so replaces the bucket (Paykit wire 5.7, Repairing; Dispatch spec 12.6 step 3).
        if decision == CreditDecision::NeedsUser && consent.maybe_credited {
            if let RecordRead::Fresh(record) = &read {
                if let Some(json) = record.content.value().filter(|_| {
                    taken(record) && record.policy == Collection::Settlements.fixed_policy()
                }) {
                    decision = decide(CurrentBucket::Opened {
                        json,
                        key: &record.key,
                    })?;
                    if let CreditDecision::Credit { twice, .. } = &decision {
                        self.note_credited_twice(number, &key, twice, &seen).await?;
                    }
                }
            }
        }
        let bucket = match decision {
            CreditDecision::Marked(mark) if mark.names(kind, &occurrence) => {
                return Ok(SettlementCredit::SameOccurrence)
            }
            CreditDecision::Marked(_) => return Ok(SettlementCredit::AlreadyCredited),
            CreditDecision::Credit { bucket, .. } => Some(bucket),
            CreditDecision::Full if kind == OccurrenceKind::PaymentWithoutRequest => {
                return Ok(SettlementCredit::Uncredited)
            }
            CreditDecision::NeedsUser | CreditDecision::Lost
                if kind == OccurrenceKind::PaymentWithoutRequest =>
            {
                return Ok(SettlementCredit::Uncredited)
            }
            CreditDecision::Full => {
                self.bucket_full_notice(number, payer, kind).await?;
                if !consent.unmarked {
                    return Err(Refusal::SettlementBucketFull { bucket: number }.into());
                }
                None
            }
            CreditDecision::NeedsUser | CreditDecision::Lost => {
                // Such a read says nothing of the bucket now, and no credit could be
                // written over it, by hand or not: it is decided again at a later read
                // (Paykit spec 8.1 step 4).
                if let RecordRead::Kept { reason, .. } = &read {
                    // A write the app doesn't take, or none, tells nothing of the credit: the
                    // settlement may be credited already (Paykit spec 8.1 step 4).
                    if let Some(error) = crate::requests::unread(reason) {
                        return Err(error);
                    }
                }
                self.raise_settlement_notice(SettlementSubject::Tag(tag), payer)
                    .await?;
                if !consent.maybe_credited || held.is_none() || decision == CreditDecision::Lost {
                    return Err(Refusal::MaybeCredited.into());
                }
                None
            }
        };
        let conditions = match current {
            // NotFound is a hosted, covering answer. The client can still hold the old
            // generation's live value, which cannot be the base of a create here.
            CurrentBucket::Absent => vec![Condition::RecordVersion {
                key,
                version: RecordVersion::NONE,
            }],
            _ => {
                let conditions = match held {
                    Some(held) => {
                        bucket_conditions(key, held, self.app.record_condition(&key).await?)
                    }
                    None => Err(Refusal::MaybeCredited.into()),
                };
                match conditions {
                    Ok(conditions) => conditions,
                    // A mark that can't be written on what was read: a payment without a
                    // request, never credited by hand, credits nothing now and is credited
                    // once the bucket reads again (Paykit spec 8.1 step 4).
                    Err(_) if kind == OccurrenceKind::PaymentWithoutRequest => {
                        return Ok(SettlementCredit::Uncredited)
                    }
                    Err(error) => return Err(error),
                }
            }
        };
        Ok(SettlementCredit::Write(Box::new(SettlementWrite {
            number,
            payer,
            conditions,
            target,
            bucket,
            kind,
        })))
    }

    /// Tell the user that bucket `number` is full, once per bucket
    /// ([`crate::NoticeKind::SettlementBucketFull`]; Paykit wire 5.7), whichever barrier
    /// found it so: its marks, or the service refusing its write for the value limit. Never
    /// for a payment without a request: its credit is never made by hand, so there is
    /// nothing for its user to do (Paykit spec 8.1 step 4). A bucket the quota refuses is
    /// told for every occurrence, as that credit waits for room its user can free.
    async fn bucket_full_notice(
        &mut self,
        number: u16,
        payer: [u8; 32],
        kind: OccurrenceKind,
    ) -> Result<()> {
        if kind == OccurrenceKind::PaymentWithoutRequest {
            return Ok(());
        }
        self.raise_settlement_notice(SettlementSubject::Bucket(number), payer)
            .await
    }

    /// Apply the receipt and the requested delivery in one batch. After a definite
    /// size refusal the user can omit the bucket and still compare its checked state.
    /// After a quota refusal the credit waits for room and is decided again then: it is
    /// never made by hand for that, whatever the user confirmed (Paykit wire 5.7).
    pub(crate) async fn submit_settlement_credit(
        &mut self,
        batch: OpBatch,
        write: SettlementWrite,
        unmarked_confirmed: bool,
        kept_at: Option<&str>,
    ) -> Result<Submitted> {
        let receipt_only =
            |batch: OpBatch| write.conditions.iter().copied().fold(batch, OpBatch::when);
        let Some(bucket) = write.bucket else {
            return Ok(self.submit(receipt_only(batch)).await?);
        };
        let (mut conditions, mut operation) = self
            .app
            .record_op(
                &write.target,
                Some(&bucket.to_json()?),
                write.conditions.clone(),
            )
            .await?;
        let creates_bucket = matches!(
            write.conditions.as_slice(),
            [Condition::RecordVersion {
                version: RecordVersion::NONE,
                ..
            }]
        );
        if creates_bucket {
            if let pubky_dispatch_core::ops::OpKind::RecordPut(put) = &mut operation {
                // A covering hosted absence can coexist with a retained pre-loss
                // value. Create at strict zero; `record_op` already populated the
                // blinded record name inputs (Dispatch wire 6.2).
                put.expected_version = RecordVersion::NONE;
                conditions.clone_from(&write.conditions);
            }
        }
        let error = match self
            .submit(batch.clone().entry((conditions, operation)))
            .await
        {
            Ok(submitted) => return Ok(submitted),
            Err(error) => error,
        };
        // The receipt updates its checked live occurrence. Only the new bucket needs another
        // record slot (Paykit wire 5.7, Dispatch wire 6.4 and 9.3). The refused batch is over,
        // its receipt and mark with it (Dispatch spec 6.4).
        if creates_bucket && refused_record_key(&error) {
            if let Err(storage) = self
                .raise_settlement_notice(SettlementSubject::Bucket(write.number), write.payer)
                .await
            {
                return Err(crate::PaykitError::SettlementNoticeUnavailable {
                    bucket: write.number,
                    submission: Box::new(error),
                    storage: Box::new(storage),
                });
            }
        } else if matches!(&error, AppError::Dispatch(answer)
            if answer.code() == Some(ErrorCode::TooLarge))
        {
            // Only a size refusal opens the receipt-only path (Paykit wire 5.7).
            self.bucket_full_notice(write.number, write.payer, write.kind)
                .await?;
            if unmarked_confirmed {
                // The refused batch's ID goes from where it was kept, so the receipt-only
                // batch can keep its own there.
                self.retire_refused_receipt_batch(kept_at).await?;
                return Ok(self.submit(receipt_only(batch)).await?);
            }
            return Err(Refusal::SettlementBucketFull {
                bucket: write.number,
            }
            .into());
        }
        Err(error.into())
    }

    /// A definite refusal releases the original batch's marker before a fresh decision: a
    /// receipt's delivery marker, or the later-write marker of the proof a stored receipt's
    /// batch opens its record with. Both hold the batch ID first.
    /// An interrupted call can still have applied and retains its exact ID.
    pub(crate) async fn retire_refused_receipt_batch(
        &mut self,
        marker: Option<&str>,
    ) -> Result<()> {
        use pubky_dispatch_client::app::{KeptBatchDrop, KeptBatchStatus};
        let Some(key) = marker else { return Ok(()) };
        let id = match crate::state::StateKey::parse(key.as_bytes()) {
            Some(crate::state::StateKey::HeldWrite { .. }) => {
                self.local_get::<[u8; 16]>(key).await?
            }
            _ => self
                .local_get::<crate::receipt_delivery::ReceiptBatch>(key)
                .await?
                .map(|state| state.id()),
        };
        let Some(id) = id else {
            return Ok(());
        };
        if matches!(
            self.app.kept_batch(id).await?,
            Some(KeptBatchStatus::Dropped {
                reason: KeptBatchDrop::Unsent | KeptBatchDrop::Refused { .. },
                ..
            })
        ) {
            self.local_delete(key).await?;
        }
        Ok(())
    }
}

/// The verified service answer for this submission (Dispatch wire 7.6 and 9.3).
fn refused_record_key(cause: &AppError) -> bool {
    matches!(cause, AppError::Dispatch(ClientError::Dispatch {
        status: 429, code: ErrorCode::QuotaExceeded, current, ..
    }) if current.get("limit").and_then(serde_json::Value::as_str) == Some("record_keys"))
}

/// The put and a receipt-only write both compare the write `held` that supplied the decision:
/// by its version or, for one taken from a recovery upload, by its exact application. That
/// alone names the write: the service can hold it at a lower version than the one its
/// original proof gave this app (Paykit wire 5.7; Dispatch wire 6.3, 7.4.14), and the put
/// builds on the service's. Over a write this app refused or didn't take, whose marks it
/// can't tell, the decision is the user's, and `current` names that write.
pub(crate) fn bucket_conditions(
    key: [u8; 32],
    held: &SharedRecord,
    current: Condition,
) -> Result<Vec<Condition>> {
    let refused = held.flagged || held.not_taken;
    match current {
        Condition::RecordVersion {
            key: actual,
            version,
        } if actual == key && (refused || version == held.version) => Ok(vec![current]),
        Condition::RecordCurrent { key: actual, .. }
            if actual == key && (refused || !held.version.is_none()) =>
        {
            Ok(vec![current])
        }
        _ => Err(Refusal::MaybeCredited.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use paykit_lib::derive::natural_key;
    use paykit_lib::records::{SeenMarks, SettlementMark};
    use pubky_dispatch_client::app::RecordContent;
    use pubky_dispatch_core::ident::NamingKey;
    use pubky_dispatch_core::shared::ApplicationRef;

    #[test]
    fn test_only_the_signed_record_key_limit_identifies_a_new_bucket_refusal() {
        let answer = |code, limit| {
            AppError::Dispatch(ClientError::Dispatch {
                status: 429,
                code,
                current: serde_json::json!({ "limit": limit }),
                message: String::new(),
                known_version: None,
                retry_after: None,
                head_present: false,
            })
        };
        assert!(refused_record_key(&answer(
            ErrorCode::QuotaExceeded,
            "record_keys"
        )));
        assert!(!refused_record_key(&answer(
            ErrorCode::RateLimited,
            "record_keys"
        )));
        assert!(!refused_record_key(&answer(
            ErrorCode::QuotaExceeded,
            "storage"
        )));
        assert!(!refused_record_key(&answer(
            ErrorCode::QuotaExceeded,
            "kept_peers"
        )));
    }

    #[test]
    fn test_only_an_intervening_loss_can_release_an_absent_bucket() {
        let loss = crate::LossBoundary {
            generation: 4,
            declared_at_ms: 50,
            uncertain_until_ms: 100,
        };
        for (boundary, latest, paid_at, confirmed, expected) in [
            (None, Some(2), 101, true, false),
            (Some(loss), None, 101, true, false),
            (Some(loss), Some(4), 101, true, false),
            (Some(loss), Some(5), 101, true, false),
            (Some(loss), Some(2), 99, false, false),
            (Some(loss), Some(2), 100, false, false),
            (Some(loss), Some(2), 100, true, true),
            (Some(loss), Some(2), 101, false, true),
        ] {
            let choice = CreditConsent {
                loss: boundary,
                uncertain: boundary.is_some_and(|loss| loss.settlement_uncertain(paid_at)),
                maybe_credited: confirmed,
                unmarked: false,
            };
            assert_eq!(choice.permits_lost_bucket(latest), expected);
        }
    }

    /// The time every mark is dated: 1 January 2026.
    const DATED_MS: u64 = 1_767_225_600_000;

    #[test]
    fn test_distinct_occurrences_compare_one_settlement_bucket() {
        let own = [21; 32];
        let naming = NamingKey::from_bytes([23; 32]);
        let tag = settlement_tag(&naming, b"one cleared settlement");
        let number = settlement_bucket(&tag);
        let key = SettlementBucket::record_key(number, &own, &naming).unwrap();
        let seen = SeenMarks::new(number);
        let held = |version| SharedRecord {
            deleted: false,
            key,
            collection: Collection::Settlements.name().to_owned(),
            policy: Collection::Settlements.fixed_policy(),
            version,
            authenticated: true,
            writer: [5; 16],
            written_at_ms: None,
            content: RecordContent::Deleted,
            doubtful: false,
            flagged: false,
            not_taken: false,
            may_be_deleted: false,
            deleted_as_held: false,
            different_write_at_held_version: false,
            divergent: false,
        };
        let kind = OccurrenceKind::OneTimeRequest;
        let requests = [[1; 32], [2; 32]]
            .map(|hash| occurrence_tag(&naming, &natural_key::request_record(&[3; 32], &hash)));
        assert_ne!(requests[0], requests[1]);
        // A distinct settlement already in this bucket exercises an ordinary update.
        let mut other = tag;
        other[2] ^= 1;
        let CreditDecision::Credit {
            bucket: initial, ..
        } = SettlementBucket::decide_credit(
            &other,
            kind,
            [0; 8],
            DATED_MS,
            &own,
            &naming,
            CurrentBucket::Absent,
            &seen,
        )
        .unwrap()
        else {
            panic!("a new bucket can hold its first mark")
        };
        let initial = initial.to_json().unwrap();
        let decide = |occurrence, current| {
            SettlementBucket::decide_credit(
                &tag, kind, occurrence, DATED_MS, &own, &naming, current, &seen,
            )
            .unwrap()
        };
        for (version, current) in [
            (RecordVersion::NONE, CurrentBucket::Absent),
            (
                RecordVersion::new(1, 48),
                CurrentBucket::Opened {
                    json: &initial,
                    key: &key,
                },
            ),
        ] {
            let compare = Condition::RecordVersion { key, version };
            let CreditDecision::Credit { bucket: first, .. } = decide(requests[0], current) else {
                panic!("first request is eligible")
            };
            let CreditDecision::Credit { bucket: second, .. } = decide(requests[1], current) else {
                panic!("second request is eligible before either is applied")
            };
            assert_ne!(first, second);
            let receipt_conditions = bucket_conditions(key, &held(version), compare).unwrap();
            assert_eq!(receipt_conditions, [compare]);
            let application = |v: RecordVersion| ApplicationRef {
                generation: v.generation,
                seq: v.version,
                item_hash: [4; 32],
            };
            let before = (!version.is_none()).then(|| (version, application(version)));
            assert!(pubky_dispatch_core::shared::version_holds(
                &key,
                version,
                before,
                &receipt_conditions
            ));
            let next = RecordVersion::new(1, 49);
            // The same receipt-only comparison no longer holds after the first request wins.
            assert!(!pubky_dispatch_core::shared::version_holds(
                &key,
                version,
                Some((next, application(next))),
                &receipt_conditions
            ));
            assert!(bucket_conditions(
                key,
                &held(version),
                Condition::RecordVersion { key, version: next }
            )
            .is_err());
            let first = first.to_json().unwrap();
            assert_eq!(
                SettlementBucket::decide_credit(
                    &tag,
                    kind,
                    requests[1],
                    DATED_MS,
                    &own,
                    &naming,
                    CurrentBucket::Opened {
                        json: &first,
                        key: &key
                    },
                    &seen
                )
                .unwrap(),
                CreditDecision::Marked(SettlementMark::new(&tag, kind, requests[0], DATED_MS))
            );
            let restored = Condition::RecordCurrent {
                key,
                revision: ApplicationRef {
                    generation: 2,
                    seq: 70,
                    item_hash: [7; 32],
                },
                deleted: false,
            };
            assert_eq!(
                bucket_conditions(key, &held(next), restored).unwrap(),
                [restored]
            );
            // Over a write the app refused or didn't take, the condition names that write, by
            // its version as by its application, never the one held.
            for (flagged, not_taken) in [(true, false), (false, true)] {
                let refused = SharedRecord {
                    flagged,
                    not_taken,
                    ..held(version)
                };
                let shown = Condition::RecordVersion { key, version: next };
                assert_eq!(bucket_conditions(key, &refused, shown).unwrap(), [shown]);
                let refused = SharedRecord {
                    version: next,
                    ..refused
                };
                assert_eq!(
                    bucket_conditions(key, &refused, restored).unwrap(),
                    [restored]
                );
            }
        }
    }
}
