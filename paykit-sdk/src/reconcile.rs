//! Reconciliation (Paykit spec 7.3; Dispatch spec 10.2, 12.4).
//!
//! After a restore, or with continuity unverified, the app is in reconcile mode and makes no
//! new attempt. [`Paykit::reconcile`] reads the shared records again, finishes the payments
//! its journal holds, and resolves every open attempt of its own on the payer's obligations
//! from the payment method's history: a handoff the history shows paid is written `done`
//! (basis `owner`) with the payer's activity record and the proof, then the proof is sent,
//! as any payment's outcome (Paykit spec 7.2 steps 3 and 4); one it shows failed `failed`.
//! A Paid answer from history declared not to survive the restore stays doubtful instead.
//! An attempt the journal doesn't hold, made after the backup a restore came from, has its
//! entry rebuilt from the records only for an outcome that can be reported; unresolved history
//! writes no entry. One whose destination the records can't tell, and so whose proof can't be
//! written, stays doubtful, a reported failure too, since a payment that completed after all
//! couldn't be reported for it. What nothing can tell stays doubtful, "may be paid", for
//! the user: [`Paykit::resolve_attempt`] writes the user's choice (`done` basis
//! `reconcile`, `unknown`, or `failed`). [`Paykit::end_reconcile`] completes Paykit's part;
//! the app stays in reconcile mode until its other protocols complete theirs.
//!
//! After a provider loss, a reconcile also lists each one-time request, and each Billing
//! Period of a subscription that may have been attempted, of the payer's records still in
//! doubt from before the loss ([`Doubtful::before_loss`], Paykit spec 7.3, "After a
//! provider loss"), with no attempt when the new service holds none. A SETTLED claim
//! resolves the doubt. A Billing Period of an earlier subscription stays held while its
//! payment history is incomplete. For a one-time request the user can confirm the doubt
//! or state it wasn't paid before that loss ([`Paykit::confirm_not_paid_before_loss`]).
//!
//! The payer pass, the reading of the payer's obligations above, needs `paykit_pay`: without it the
//! Dispatch answers no claim read. After a restore, no new attempt is made and nothing is
//! handed off until a reconcile under `paykit_pay` has run it, even once reconcile mode has ended,
//! since only it finds the attempts made after the backup ([`ReconcileReport::payer_skipped`]).
//!
//! Only the payee's yes counts: a receipt settles an attempt; nothing from the payee shows an
//! attempt wasn't paid (Paykit spec 7.3).

use std::collections::{HashMap, HashSet};

use paykit_lib::app_record::PROTOCOL_NAME;
use paykit_lib::bodies::RequestDestination;
use paykit_lib::collections::Collection;
use paykit_lib::derive::natural_key;
use paykit_lib::periods::{BillingPeriod, PeriodRef};
use paykit_lib::records::{ActivityRecord, ActivitySide, DestinationSource, RecordBinding};
use paykit_lib::{AttemptId, Body};
use pubky_dispatch_client::app::{
    AppError, ClaimOp, ObligationDeadline, OpBatch, RecordContent, Refusal as ClientRefusal,
    UserConfirmed,
};
use pubky_dispatch_core::claims::{Basis, ClaimStatus, Outcome};
use pubky_dispatch_core::ops::{Condition, OpKind};

use crate::activity::ActivityTarget;
use crate::destination::Carrier;
use crate::error::{PaykitError, Refusal, Result};
use crate::heap::on_heap;
use crate::hold::RestoreHold;
use crate::journal::{Destination, JournalEntry, KeptAmount, KeptPeriod, Stage};
use crate::pay::{history_vouches, own_deadline, stops_resume, PayOutcome, Verdict, Written};
use crate::paykit::Paykit;
use crate::rail::{RailOutcome, RailPaid};
use crate::records::KeptMessage;
use crate::requests::{cancelled, rejected, request_of};
use crate::state::key;

/// The reads in a row that may stop short of the feed while a finish still answers
/// [`ReconcileFinish::Later`]; from then on it is refused for now
/// (`Paykit::refuse_while_reads_fall_short`). A restore's listing takes a few such reads of
/// its own. One that takes more only makes the finish a refusal the host tries again after,
/// until a read gets to the feed.
const READS_SHORT_OF_FEED: u32 = 5;

/// How the user resolves a doubtful attempt (Paykit spec 7.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Resolution {
    /// `done`, basis `reconcile`: the user confirms it was paid; the claim is SETTLED.
    Done,
    /// `unknown`: the claim is FREE, and its next attempt is flagged `possibly_duplicate`.
    Unknown,
    /// `failed`: definitively not paid.
    Failed,
}

/// An obligation that may already be paid, shown to the user (Paykit spec 7.1, 7.3).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Doubtful {
    /// The claim key.
    pub obligation: [u8; 32],
    /// The attempts in doubt: `unknown`, or open and orphaned or unresolved here. Empty for
    /// an obligation in doubt only after a provider loss ([`Doubtful::before_loss`]): the
    /// attempts the old service took don't reach the new one.
    pub attempts: Vec<AttemptId>,
    /// The payee, when the app's records name the obligation.
    pub payee: Option<[u8; 32]>,
    /// The request, when there is one.
    pub request_hash: Option<[u8; 32]>,
    /// The obligation is in doubt after a provider loss (Paykit spec 7.3, "After a provider
    /// loss"): a one-time request payable before the loss, not answered here, whose claim at
    /// the new service isn't SETTLED, so another own app, or this one, may have paid it at
    /// the old service. It is listed as [`crate::RequestStatus::MayBePaid`] shows the
    /// request, until its claim shows it SETTLED or the user states it wasn't paid before
    /// the loss. The host shows the user that it may already be paid; the user pays it by
    /// hand over the doubt ([`crate::PayOptions::with_may_be_paid_confirmed`], with the
    /// doubt [`Paykit::pay_request`] refuses it with) or states it wasn't paid
    /// ([`Paykit::confirm_not_paid_before_loss`], with this loss). A newer loss lists it
    /// again, under that loss. A Billing Period of an earlier subscription stays held while
    /// its payment history is incomplete. `None` for an obligation no provider loss leaves in doubt.
    pub before_loss: Option<crate::LossBoundary>,
}

/// What a reconciliation did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ReconcileReport {
    /// The outcomes of the payments it finished.
    pub resolved: Vec<PayOutcome>,
    /// What stays doubtful, for the user: the attempts nothing here could resolve, and the
    /// obligations a provider loss leaves in doubt ([`Doubtful::before_loss`]).
    pub doubtful: Vec<Doubtful>,
    /// The payer pass was skipped, the certificate lacking `paykit_pay`: the payer's obligations
    /// weren't read, so `doubtful` holds only the client's own doubtful claims, and none a
    /// provider loss leaves in doubt. After a restore, no new attempt is made until a
    /// reconcile under `paykit_pay` runs the pass, also after [`Paykit::end_reconcile`].
    pub payer_skipped: bool,
}

/// What a claim read showed, for the doubts it may retire ([`Paykit::retire_doubts`]).
#[derive(Clone)]
pub(crate) struct ClaimSeen {
    /// The claim is settled.
    settled: bool,
    /// The attempts it lists.
    attempts: Vec<[u8; 16]>,
}

/// An obligation of the payer's records.
struct Obligation {
    claim_key: [u8; 32],
    payee: [u8; 32],
    request_hash: Option<[u8; 32]>,
    /// The request record, or a payment without a request's record.
    record: ActivityRecord,
    /// The Billing Period, for a recurring request.
    period: Option<BillingPeriod>,
    /// The natural key of the record its outcome writes: the request's, the period's, or
    /// the payment's.
    natural_key: Vec<u8>,
}

enum RebuiltEntry {
    Unrebuildable,
    Entry(Box<JournalEntry>),
}

impl Paykit {
    /// The obligations of the payer's `records` (Paykit spec 7.3): each one-time request's,
    /// each payment without a request's, and, for a recurring request, every Billing Period
    /// its request record lists in `attempted_periods`, where every attempt on a period is
    /// listed from its own batch on until its claim has no open or `unknown` attempt, and
    /// every period of it a period record names (Paykit spec 8.2).
    ///
    /// # Errors
    ///
    /// A corrupt store for a listed start whose recurrence can't be computed.
    fn obligations(&self, records: &[ActivityRecord]) -> Result<Vec<Obligation>> {
        let mut out = Vec::new();
        let mut periods: Vec<([u8; 32], [u8; 32], u64)> = Vec::new();
        for record in records {
            match record.binding() {
                Ok(RecordBinding::Request { request_hash }) => {
                    let payee = record.counterparty;
                    if request_of(record).is_some_and(|(_, body)| body.is_recurring()) {
                        periods.extend(
                            record
                                .attempted_periods
                                .iter()
                                .map(|start| (payee, request_hash, *start)),
                        );
                        continue;
                    }
                    out.push(Obligation {
                        claim_key: self.obligation(&payee, &request_hash, 0),
                        payee,
                        request_hash: Some(request_hash),
                        record: record.clone(),
                        period: None,
                        natural_key: natural_key::request_record(&payee, &request_hash),
                    });
                }
                Ok(RecordBinding::Period {
                    request_hash,
                    billing_period,
                }) => periods.push((
                    record.counterparty,
                    request_hash,
                    billing_period.start_secs(),
                )),
                Ok(RecordBinding::Unrequested) => {
                    if let Some(attempt) = record.attempt_id {
                        out.push(Obligation {
                            claim_key: self.payment_obligation(&attempt),
                            payee: record.counterparty,
                            request_hash: None,
                            record: record.clone(),
                            period: None,
                            natural_key: natural_key::payer_payment_record(
                                &self.identity(),
                                &attempt,
                            ),
                        });
                    }
                }
                _ => {}
            }
        }
        periods.sort_unstable();
        periods.dedup();
        for (payee, request_hash, start) in periods {
            // The period of a request the app holds, by its recurrence; a start that names
            // no Billing Period of it is no period's (Paykit wire 5.3).
            let Some((record, body)) = records.iter().find_map(|record| {
                let (stored, body) = request_of(record)?;
                (stored.hash() == request_hash && record.counterparty == payee)
                    .then_some((record, body))
            }) else {
                continue;
            };
            let period = match body
                .recurrence
                .as_ref()
                .map(|r| r.by_start_secs(start))
                .transpose()?
            {
                Some(Some(period)) => period,
                _ => continue,
            };
            out.push(Obligation {
                claim_key: self.obligation(&payee, &request_hash, start),
                payee,
                request_hash: Some(request_hash),
                record: record.clone(),
                period: Some(period),
                natural_key: natural_key::period_record(&payee, &request_hash, start),
            });
        }
        Ok(out)
    }

    /// The provider loss that leaves `obligation`, a one-time request's or a Billing
    /// Period's, in doubt (Paykit spec 7.3), its claim at the new service not SETTLED, which
    /// the caller judges first: as the request's status reads
    /// [`crate::RequestStatus::MayBePaid`] for the loss, the request record showing it neither
    /// rejected nor cancelled, and the record of the occurrence not showing it paid. A Billing
    /// Period may have been paid early, before the signed subscription's service was lost.
    async fn request_loss_doubt(
        &self,
        obligation: &Obligation,
    ) -> Result<Option<crate::LossBoundary>> {
        let record = &obligation.record;
        let Some((stored, body)) = request_of(record) else {
            return Ok(None);
        };
        if obligation.request_hash.is_none()
            || body.is_recurring() != obligation.period.is_some()
            || rejected(record)
            || cancelled(record)
        {
            return Ok(None);
        }
        let paid = match obligation.period {
            None => record.shows_paid(),
            Some(_) => self
                .held_activity(&ActivityTarget::payer(obligation.natural_key.clone()))
                .await?
                .is_some_and(|period| period.shows_paid()),
        };
        if paid {
            return Ok(None);
        }
        Ok(self
            .loss_doubt(
                &obligation.claim_key,
                Some(stored),
                obligation.period.map(PeriodRef::from),
                pubky_dispatch_client::app::Initiator::User,
            )
            .await?
            .real_boundary())
    }

    pub(crate) async fn payer_records(&self) -> Result<Vec<ActivityRecord>> {
        Ok(self
            .payer_records_with_keys()
            .await?
            .into_iter()
            .map(|(_, record)| record)
            .collect())
    }

    pub(crate) async fn payer_records_with_keys(&self) -> Result<Vec<([u8; 32], ActivityRecord)>> {
        let own = self.identity();
        let mut out = Vec::new();
        for held in self
            .app
            .records_of(Collection::PayerActivity.name())
            .await?
        {
            let Some(value) = held.content.value() else {
                continue;
            };
            if let Some(record) = crate::records::bind_activity(
                value,
                &own,
                ActivitySide::Payer,
                None,
                &held.key,
                |t| self.app.record_key(t).ok(),
            ) {
                out.push((held.key, record));
            }
        }
        Ok(out)
    }

    /// Reconcile (Paykit spec 7.3, Dispatch spec 12.4): read the records again, finish the
    /// journal's payments, resolve the own open attempts the payment method's history can,
    /// and report what stays doubtful. An own attempt the journal lacks that was marked `failed`
    /// has its proof sent too, once the method's own answer to its handoff says it was paid
    /// ([`crate::Rail::handoff_answer`]). The app stays in reconcile mode until
    /// [`Paykit::end_reconcile`].
    ///
    /// # Errors
    ///
    /// Returns [`crate::Refusal::NotNow`] while more collection pages remain or a wider
    /// certificate's scope keys are missing. Call again to continue the listing. The payer
    /// pass needs the keys to read every obligation. [`Paykit::resume_payments`] can still
    /// finish payments already handed off. Client and rail errors propagate to the caller.
    /// The listing first tells a change of the public endpoints saved earlier and not
    /// signed: while it can't, the call ends before it lists, with the store's failure, an
    /// alarm or [`crate::Refusal::HeldForUser`] as itself, or otherwise with
    /// [`crate::Refusal::NotNow`] ([`crate::NotNowReason::EndpointChangeUntold`]) (Paykit
    /// spec 4, "Changes saved and not yet signed").
    pub async fn reconcile(&mut self) -> Result<ReconcileReport> {
        // A delivery operation for the whole call (Paykit spec 8.1).
        let _delivery = self.delivery_operation();
        // The call's future goes on the heap, as `receive`'s does: it nests deep.
        on_heap(|| self.reconcile_inner(false)).await
    }

    /// The reconciliation. `finishing` for [`Paykit::finish_reconcile`], which runs it only
    /// once this load read the feed and the records are listed: it reads neither again, and a
    /// payer pass it runs leaves the restore's mark (`Paykit::payer_pass_owed`) for the end
    /// that answers it.
    async fn reconcile_inner(&mut self, finishing: bool) -> Result<ReconcileReport> {
        self.refresh_own()?;
        if !finishing {
            on_heap(|| self.first_read_before_writing()).await?;
            self.refresh_own()?;
            self.list_records(crate::ListingRetry::Reconcile).await?;
        }
        on_heap(|| self.repair_settlement_buckets()).await?;
        // After a restore, the counterparties of the open requests the records now show are
        // asked to re-send from the backup's cursor time, once (`hold.rs`, Paykit spec 7.2);
        // what isn't sent now goes at the next receive. The hold read here also supplies the
        // restore provenance below.
        let restore_hold = self.local_get::<RestoreHold>(key::RESTORE_HOLD).await?;
        if restore_hold.as_ref().is_some_and(RestoreHold::asks_due) {
            on_heap(|| self.queue_restore_asks()).await?;
        }
        let _ = Box::pin(self.send_asks(&mut None)).await;
        let payer_pass = self.holds("paykit_pay");
        let _ = self.resume_payments().await?;
        let mut report = ReconcileReport {
            resolved: Vec::new(),
            doubtful: Vec::new(),
            payer_skipped: !payer_pass,
        };
        // The journal, and the facts no entry holds, whose doubts this pass may retire.
        let (journal, loose) = self.journal_and_loose_facts().await?;
        let journal: Vec<JournalEntry> = journal.into_iter().map(|(entry, _)| entry).collect();
        let journaled: HashSet<[u8; 16]> = journal
            .iter()
            .filter(|e| e.open())
            .filter_map(|e| e.attempt().ok().map(AttemptId::to_bytes))
            .collect();
        let restored_uncertain: HashSet<[u8; 16]> = journal
            .iter()
            .filter(|e| e.open() && e.restored && e.rail_proof.is_none())
            .filter_map(|e| e.attempt().ok().map(AttemptId::to_bytes))
            .collect();
        // Whether a restore left each journaled attempt in doubt, finished ones included: the
        // entry's own mark, never the restore hold, which stays after the restore it was made for.
        let entry_restored: HashMap<[u8; 16], bool> = journal
            .iter()
            .filter_map(|e| {
                e.attempt()
                    .ok()
                    .map(|id| (id.to_bytes(), e.restored_for_history()))
            })
            .collect();
        // Attempts that ended their wait before the handoff: never handed to the method, so
        // it is never asked about them; the resume writes their `failed`.
        let ended_unfunded: HashSet<[u8; 16]> = journal
            .iter()
            .filter(|e| e.ended_unfunded)
            .filter_map(|e| e.attempt().ok().map(AttemptId::to_bytes))
            .collect();
        // Without `paykit_pay` the app reads no claim (the service refuses it without
        // `claims.read`): the payer records' obligations wait for an app holding it, and
        // the client's own doubtful claims below are still reported.
        let records = if payer_pass {
            self.payer_records().await?
        } else {
            Vec::new()
        };
        let me = self.app_id();
        // An attempt the journal doesn't hold may be one a restore lost.
        let unjournaled_restored = restore_hold.is_some()
            || self.app.restore_held_cursor().is_some()
            || self.payer_pass_owed().await?;
        let declaration = self.rail.declaration();
        // Each claim this pass read, for the doubts it may retire.
        let mut claims_read: HashMap<[u8; 32], Option<ClaimSeen>> = HashMap::new();
        for obligation in self.obligations(&records)? {
            let mut read = self.app.read_claim(&obligation.claim_key).await?;
            let attempts = read
                .as_ref()
                .map(|read| read.view.attempts.clone())
                .unwrap_or_default();
            let mut resolved_here = false;
            let mut doubtful = Vec::new();
            for attempt in &attempts {
                let open = matches!(attempt.outcome, Outcome::Open | Outcome::Unknown);
                let id = AttemptId::from_bytes(attempt.attempt_id);
                // An own attempt written `failed`, as by the user, that no entry holds for a
                // resume to ask about: once the method's own answer to the handoff says it was
                // paid, its proof is sent all the same (Paykit spec 7.1, No new attempt once
                // paid).
                let paid_after_failure = attempt.outcome == Outcome::Failed
                    && attempt.owner == me
                    && !entry_restored.contains_key(&attempt.attempt_id)
                    && matches!(self.own_answer(id, me).1, Some(RailOutcome::Paid(_)));
                if !open && !paid_after_failure {
                    continue;
                }
                if journaled.contains(&attempt.attempt_id) {
                    if !history_vouches(&declaration, true)
                        && restored_uncertain.contains(&attempt.attempt_id)
                    {
                        doubtful.push(id);
                    }
                    continue;
                }
                if attempt.owner == me && !ended_unfunded.contains(&attempt.attempt_id) {
                    // An own attempt the journal doesn't hold, such as one made after the
                    // backup a restore came from: the method's history decides, and the
                    // outcome goes the normal way, `done` with the activity record and the
                    // proof in one batch, then the proof to the payee (Paykit spec 7.2 steps 3
                    // and 4). A payment whose destination the records can't tell stays
                    // doubtful: its proof can't be written. After a restore, so does any
                    // answer the method's history can't vouch for, a Failed one included: it
                    // would free the claim for a second payment of what may be paid, or turn
                    // the user's `unknown` into `failed` (Paykit spec 7.2, 7.3; Dispatch spec
                    // 12.4). The method's own answer to the handoff still finishes it.
                    let restored = entry_restored
                        .get(&attempt.attempt_id)
                        .copied()
                        .unwrap_or(unjournaled_restored);
                    // The claim may show the attempt `unknown`: a kept failure is no reason to
                    // skip a history that shows it paid since.
                    // Judged as the claim shows the attempt, with no journaling time: the
                    // history's silence decides nothing here, as past its retention.
                    let verdict = self
                        .verdict(id, me, &obligation.claim_key, restored, None)
                        .await?;
                    match verdict {
                        Verdict::Paid(RailPaid {
                            proof, paid_at_ms, ..
                        }) => {
                            // That the payment was made is kept for its obligation first,
                            // whether or not an entry can be rebuilt: a doubt left for want
                            // of a destination never lets a confirmed payment go again. It is
                            // kept by the later of the claim's pin and the deadline this app
                            // computes from the request or its Billing Period, none (a
                            // payment without a request) keeping it for good (Paykit spec
                            // 7.1, No new attempt once paid).
                            let own = match request_of(&obligation.record) {
                                Some((_, body)) => {
                                    body.attempt_deadline(obligation.period.as_ref())?
                                }
                                None => None,
                            };
                            let deadline = crate::state::named_deadline(
                                true,
                                read.as_ref().and_then(|read| read.view.deadline),
                                Some(own),
                            );
                            self.saw_paid(
                                &id,
                                obligation.claim_key,
                                crate::journal::PaidSource::PaidHistory,
                                deadline,
                            )
                            .await?;
                            if let RebuiltEntry::Entry(mut entry) =
                                self.rebuilt_entry(&obligation, id, restored).await?
                            {
                                // Kept first: a report whose write fails leaves it for a
                                // resume, as [`PayOutcome::PaidOutcomeUnwritten`] says.
                                self.learn_paid(&mut entry, proof, paid_at_ms).await?;
                                let outcome = self.report(&mut entry).await?;
                                self.record_payment_outcome(&outcome).await?;
                                resolved_here = true;
                                continue;
                            }
                        }
                        Verdict::NotMade if open => {
                            // Reported failed by the method, so asked again while its history
                            // keeps the handoff, and a payment that completed after all sends
                            // its proof (Paykit spec 7.2): only with an entry that can do it.
                            // Without one, writing `failed` would free the claim for a second
                            // payment while a late success could never be reported: the
                            // attempt stays doubtful, for a receipt or the user.
                            if let RebuiltEntry::Entry(mut entry) =
                                self.rebuilt_entry(&obligation, id, restored).await?
                            {
                                // Kept first: a report whose write fails leaves it for a
                                // resume, as [`PayOutcome::PaidOutcomeUnwritten`] says.
                                self.learn_failed(&mut entry, true).await?;
                                let outcome = self.report(&mut entry).await?;
                                self.record_payment_outcome(&outcome).await?;
                                resolved_here = true;
                                continue;
                            }
                        }
                        // A payment running or in doubt stays doubtful; the verdict kept
                        // the doubt beside the attempt for every later pass.
                        Verdict::NotMade | Verdict::Running | Verdict::Doubt | Verdict::NoWord => {}
                    }
                }
                if open {
                    doubtful.push(id);
                }
            }
            // An outcome written here may have settled the claim: it is read again for the
            // doubt a provider loss leaves.
            if resolved_here {
                read = self.app.read_claim(&obligation.claim_key).await?;
            }
            let settled = read
                .as_ref()
                .is_some_and(|read| read.view.status == ClaimStatus::Settled);
            claims_read.insert(
                obligation.claim_key,
                read.as_ref().map(|read| ClaimSeen {
                    settled,
                    attempts: read.view.attempts.iter().map(|a| a.attempt_id).collect(),
                }),
            );
            // A claim read SETTLED keeps its mark, after this obligation's own work, as the
            // feed's read of it does: it outlasts the claim and the client's evidence of it
            // (Paykit spec 7.2, Kept proofs).
            if settled {
                self.keep_settled_mark(&obligation.claim_key).await?;
            }
            let before_loss = if settled {
                None
            } else {
                self.request_loss_doubt(&obligation).await?
            };
            if !doubtful.is_empty() || before_loss.is_some() {
                report.doubtful.push(Doubtful {
                    obligation: obligation.claim_key,
                    attempts: doubtful,
                    payee: Some(obligation.payee),
                    request_hash: obligation.request_hash,
                    before_loss,
                });
            }
        }
        for (claim_key, doubt) in self.app.doubtful_claims().await? {
            let mut attempts: Vec<_> = doubt
                .unknown
                .iter()
                .chain(doubt.orphaned.iter())
                .map(|a| AttemptId::from_bytes(*a))
                .collect();
            attempts.sort_unstable();
            attempts.dedup();
            if let Some(row) = report
                .doubtful
                .iter_mut()
                .find(|d| d.obligation == claim_key)
            {
                for attempt in attempts {
                    if !row.attempts.contains(&attempt) {
                        row.attempts.push(attempt);
                    }
                }
                continue;
            }
            report.doubtful.push(Doubtful {
                obligation: claim_key,
                attempts,
                payee: None,
                request_hash: None,
                before_loss: None,
            });
        }
        // The doubts no reader can consult any more go (Paykit spec 7.2).
        self.retire_doubts(loose, claims_read, payer_pass).await?;
        // Every own attempt on the payer's obligations was read: new attempts may follow
        // once reconcile mode ends.
        if payer_pass && !finishing {
            self.payer_pass_ran().await?;
        }
        report.resolved = self.payment_outcomes().await?;
        Ok(report)
    }

    /// Retire each doubt a running payment left that no reader can consult any more
    /// ([`crate::journal::AttemptFacts::running_seen`]), for an attempt no journal entry
    /// holds (`loose`, read with the journal): its claim is settled, by this app's settled
    /// mark or a claim read, or no longer lists the attempt, or is gone. A doubt raised later
    /// in the same pass is on an attempt the claim shows open or `unknown`, which no end
    /// retires yet. `read` holds the claims this pass read; any other
    /// claim a doubt names is read here, where the app may read claims (`may_read`).
    /// Nothing else ends a doubt: not age, and not the attempt showing `failed` on a claim
    /// not settled, which the check before a new payment still judges with it (Paykit spec
    /// 7.2; Dispatch spec 6.3). An attempt a journal entry holds keeps its doubt with the
    /// entry, and the entry's prune leaves it here.
    pub(crate) async fn retire_doubts(
        &mut self,
        loose: Vec<crate::journal::AttemptFacts>,
        mut read: HashMap<[u8; 32], Option<ClaimSeen>>,
        may_read: bool,
    ) -> Result<()> {
        // Only which attempts held a doubt, and on which claim, is taken from the facts read
        // with the journal: the facts themselves are read again where a doubt is retired, after
        // this pass's own writes ([`Paykit::retire_doubt`]).
        let doubts: Vec<(String, [u8; 32])> = loose
            .into_iter()
            .filter_map(|facts| {
                let claim = facts.running_seen?.obligation;
                Some((facts.attempt_id, claim))
            })
            .collect();
        for (attempt, claim) in doubts {
            let attempt = AttemptId::parse(&attempt).map_err(|_| PaykitError::corrupt())?;
            let marked = self
                .local_get::<crate::state::SettledObligation>(&key::settled_obligation(&claim))
                .await?
                .is_some();
            let ended = if marked {
                true
            } else {
                let seen = match read.get(&claim) {
                    Some(seen) => seen.clone(),
                    None if may_read => {
                        let seen = self.app.read_claim(&claim).await?.map(|read| ClaimSeen {
                            settled: read.view.status == ClaimStatus::Settled,
                            attempts: read.view.attempts.iter().map(|a| a.attempt_id).collect(),
                        });
                        read.insert(claim, seen.clone());
                        seen
                    }
                    None => continue,
                };
                seen.is_none_or(|seen| seen.settled || !seen.attempts.contains(&attempt.to_bytes()))
            };
            if ended {
                self.retire_doubt(&attempt, &claim).await?;
            }
        }
        Ok(())
    }

    /// Clear `attempt`'s doubt on the claim `claim` in its facts as they are now, the writes
    /// this reconcile made to them included (a sighting, a proof), and delete the facts only
    /// where no journal entry holds the attempt, nothing else in them still guards it with no
    /// entry ([`crate::journal::AttemptFacts::guards_without_entry`]) and no record of the
    /// obligation seen paid names it. Facts that no longer hold that doubt are left as they
    /// are.
    async fn retire_doubt(&mut self, attempt: &AttemptId, claim: &[u8; 32]) -> Result<()> {
        let Some(facts) = self.attempt_facts(attempt).await? else {
            return Ok(());
        };
        if facts.running_seen.map(|seen| seen.obligation) != Some(*claim) {
            return Ok(());
        }
        let journaled = self
            .local_get::<crate::state::StoredEntry>(&key::journal(attempt))
            .await?
            .is_some();
        let next = crate::journal::AttemptFacts {
            running_seen: None,
            ..facts
        };
        let named = match self
            .local_get::<crate::state::ObligationPaidSeen>(&key::obligation_paid_seen(claim))
            .await?
        {
            Some(record) => record.attempt_ids()?.contains(attempt),
            None => false,
        };
        let mut tx = crate::state::Tx::default();
        if journaled || next.guards_without_entry() || named {
            next.check()?;
            tx.put(&key::attempt_facts(attempt), &next)?;
        } else {
            tx.delete(&key::attempt_facts(attempt));
        }
        self.local_commit(tx).await
    }

    /// The journal entry of an own attempt on `obligation` the journal doesn't hold, rebuilt
    /// from the payer's request record and the payee's lists, enough for its outcome and its
    /// proof (Paykit spec 7.2, Paykit wire 4.10): the request's amount, label and deadline,
    /// the Billing Period's for a period, and the destination paid. They can't when a
    /// request's own endpoints leave more than one usable, a list endpoint was
    /// not marked used by this attempt at the version held, a later Billing Period of a
    /// request with `per_period_endpoints` paid to its period details' destination, or a
    /// payment without a request has no record of the amount its proof states. The entry is
    /// restored, so it is never handed off again, and vouched for by the method's history as
    /// the reconcile judged the attempt (`restored`, [`JournalEntry::history_vouched`]), so its
    /// later verdicts apply the rule the one that rebuilt it did ([`Paykit::verdict`]).
    async fn rebuilt_entry(
        &mut self,
        obligation: &Obligation,
        attempt: AttemptId,
        restored: bool,
    ) -> Result<RebuiltEntry> {
        let (Some(request_hash), Some((stored, body))) =
            (obligation.request_hash, request_of(&obligation.record))
        else {
            return Ok(RebuiltEntry::Unrebuildable);
        };
        let target = ActivityTarget::payer(natural_key::request_record(
            &obligation.payee,
            &request_hash,
        ));
        if body.is_recurring() != obligation.period.is_some()
            || self
                .activity_base_changed(&self.activity_key(&target)?)
                .await?
        {
            return Ok(RebuiltEntry::Unrebuildable);
        }
        // The request's destination serves a period unless the request has
        // `per_period_endpoints` and it isn't the first (Paykit spec 8.2).
        if let Some(period) = obligation.period {
            let first = body
                .recurrence
                .as_ref()
                .ok_or_else(PaykitError::corrupt)?
                .first()?;
            if body.per_period_endpoints && period != first {
                return Ok(RebuiltEntry::Unrebuildable);
            }
        }
        let (destination, carrier) = match &body.destination {
            RequestDestination::Endpoints(endpoints) => {
                let mut usable = endpoints.iter().filter(|(id, _)| {
                    body.accepted_payment_endpoint_identifiers
                        .as_ref()
                        .is_none_or(|ids| ids.contains(id))
                });
                let (Some((id, payload)), None) = (usable.next(), usable.next()) else {
                    return Ok(RebuiltEntry::Unrebuildable);
                };
                let destination = Destination::new(
                    stored.message().from.app_id,
                    id,
                    payload,
                    DestinationSource::Request,
                    None,
                    false,
                );
                (destination, Carrier::Message(Box::new(stored.clone())))
            }
            RequestDestination::RequiredApp(_) | RequestDestination::Any => {
                let required = match &body.destination {
                    RequestDestination::RequiredApp(app) => Some(*app),
                    _ => None,
                };
                // Every single-use mark that names the attempt, in a list the request allows:
                // of its required app, if any, at the version held, for an endpoint the list
                // carries and the request accepts (Paykit wire 4.5, 5.4). Kept once each, by
                // app, endpoint and version; the destination is known only when one is left.
                let mut found: std::collections::BTreeMap<_, (Destination, Carrier)> =
                    std::collections::BTreeMap::new();
                for list in self.lists_of(&obligation.payee).await? {
                    if required.is_some_and(|app| app != list.app_id) {
                        continue;
                    }
                    let Body::PrivatePaymentList(listed) = list.list.body() else {
                        continue;
                    };
                    for mark in list.used.iter().filter(|u| u.attempt_id == attempt) {
                        let accepted = body
                            .accepted_payment_endpoint_identifiers
                            .as_ref()
                            .is_none_or(|ids| ids.contains(&mark.endpoint));
                        let Some(endpoint) = listed
                            .payment_endpoints
                            .get(&mark.endpoint)
                            .filter(|e| accepted && e.single_use && listed.version == mark.version)
                        else {
                            continue;
                        };
                        found.insert(
                            (list.app_id, mark.endpoint.as_str().to_owned(), mark.version),
                            (
                                Destination::new(
                                    list.app_id,
                                    &mark.endpoint,
                                    &endpoint.payload,
                                    DestinationSource::List,
                                    Some(mark.version),
                                    true,
                                ),
                                Carrier::Message(Box::new(list.list.clone())),
                            ),
                        );
                    }
                }
                if found.len() != 1 {
                    return Ok(RebuiltEntry::Unrebuildable);
                }
                let Some((_, found)) = found.pop_first() else {
                    return Ok(RebuiltEntry::Unrebuildable);
                };
                found
            }
        };
        // The rail's history establishes an outcome but cannot identify the signed rate
        // details the user selected. A cross-asset period proof needs their exact hash.
        if matches!(
            body.conversion,
            Some(paykit_lib::bodies::Conversion::PerPeriod)
        ) && destination.endpoint_id()?.asset_segment() != Some(body.amount.asset.as_str())
        {
            return Ok(RebuiltEntry::Unrebuildable);
        }
        let allowance = if let Some(id) = &obligation.record.allowance_id {
            let Some(under) = on_heap(|| {
                self.restored_payment_allowance(
                    &obligation.payee,
                    id,
                    &obligation.claim_key,
                    attempt,
                )
            })
            .await?
            else {
                return Ok(RebuiltEntry::Unrebuildable);
            };
            Some(under)
        } else {
            None
        };
        let mut entry = JournalEntry {
            // The claim alone cannot establish that the user started this payment.
            user_started: false,
            allowance,
            attempt_id: attempt.to_text(),
            obligation: obligation.claim_key,
            payee: obligation.payee,
            request_hash: Some(pubky_dispatch_core::enc::b64(&request_hash)),
            natural_key: obligation.natural_key.clone(),
            amount: KeptAmount::of(&body.amount),
            payment_amount: KeptAmount::of(&body.amount),
            destination,
            deadline: body.attempt_deadline(obligation.period.as_ref())?,
            stage: Stage::Paying,
            step: None,
            label: body.label.as_ref().map(|l| l.as_str().to_owned()),
            payment_reference: Some(body.payment_reference.as_str().to_owned()),
            // The acceptance went with the payment from the device that made it, or the proof
            // stands for it: none is signed again.
            acceptance_owed: false,
            acceptance_msg_id: None,
            acceptance_plaintext: None,
            acceptance_cert: None,
            acceptance_released: false,
            acceptance_withdrawn: false,
            rail_proof: None,
            paid_at_ms: None,
            proof_msg_id: None,
            offline: None,
            commit_pending: false,
            staged_blocked_confirmed: false,
            staged_unconfirmed_identity: None,
            staged_doubt_confirmed: Vec::new(),
            ended_unfunded: false,
            // Never handed off again, whatever the reconcile judged; the history vouches as
            // that judgement says.
            restored: true,
            history_vouched: !restored,
            journaled_at_ms: self.now(),
            allowance_expires_at_ms: None,
            carrier: None,
            carrier_record: None,
            read_limits: None,
            attempt_proof: None,
            failed_by_method: false,
            ask_method: false,
            never_dispatched: false,
            user_paid: false,
            request: Some(KeptMessage::of(stored)),
            record_held: false,
            transfer_bound: None,
            price: None,
            failed_on_claim: false,
            failed_before_call: false,
            user_resolved: None,
            billing_period: obligation
                .period
                .map(|period| KeptPeriod::of(&PeriodRef::from(period))),
        };
        entry.keep_carrier(&carrier);
        Ok(RebuiltEntry::Entry(Box::new(entry)))
    }

    /// Write the user's resolution of a doubtful attempt (Paykit spec 7.3): `done` with basis
    /// `reconcile` or `unknown` for an orphaned attempt, `failed` for an `unknown` one or an
    /// orphaned one whose owner isn't current. An attempt of this app's own is reported as
    /// its owner reports it: `done` with basis `owner`, or `failed` (Dispatch spec 10.2 rows 2
    /// and 5). The user has seen "may already be paid". The attempt's journal entry, if this
    /// app holds one, is finished in the same batch.
    ///
    /// `done`, whatever its basis, never goes without the payer's activity record's update in
    /// its batch (Paykit spec 7.2 step 3), as at a payment's outcome:
    ///
    /// - an own attempt the method reported paid (`RailPaid`) is written as its outcome is,
    ///   with the acceptance and the proof placed and the proof queued;
    /// - otherwise the record gets the journaled acceptance, if any, and `status` `paid`,
    ///   built on the version held; an absent or deleted record is rebuilt from the journal
    ///   entry, and one that doesn't read, with no copy this app trusts, holds;
    /// - for a Billing Period the shared record must carry the signed proof of this
    ///   attempt. The claim expires, and a period's status does not establish payment;
    /// - a record this app can't find or rebuild holds too ([`Refusal::RecordHeld`]).
    ///
    /// `unknown` and `failed` move no money toward the payee and need no record update. Neither
    /// is taken for an own attempt whose payment the method reported made, and `failed` is
    /// taken for no attempt this installation saw paid, whichever app made it.
    ///
    /// # Errors
    ///
    /// [`Refusal::NotFound`] for a claim without the attempt, unless it is this app's own
    /// restored handoff still open, which no claim shows, as after a provider loss: the
    /// user's `done` or `failed` then finishes its journal entry, `done` with the record's
    /// update, and writes no claim entry (Paykit spec 7.2, 8.4), while `unknown` is refused;
    /// [`Refusal::AlreadyPaid`] for
    /// `failed` or `unknown` on an own attempt the method reported paid, and for `failed` on
    /// any attempt this installation saw paid; [`Refusal::RecordHeld`] for a
    /// `done` whose record can't be updated, with nothing written; the Dispatch's refusal, such
    /// as `409 conflict`, for a resolution its rows don't allow now.
    pub async fn resolve_attempt(
        &mut self,
        obligation: &[u8; 32],
        attempt: AttemptId,
        resolution: Resolution,
        _confirmed: UserConfirmed,
    ) -> Result<()> {
        // A delivery operation for the whole call (Paykit spec 8.1).
        let _delivery = self.delivery_operation();
        // The call's future goes on the heap, as `receive`'s does: it nests deep.
        on_heap(|| self.resolve_attempt_inner(obligation, attempt, resolution, _confirmed)).await
    }

    async fn resolve_attempt_inner(
        &mut self,
        obligation: &[u8; 32],
        attempt: AttemptId,
        resolution: Resolution,
        _confirmed: UserConfirmed,
    ) -> Result<()> {
        self.refresh_own()?;
        on_heap(|| self.first_read_before_writing()).await?;
        self.refresh_own()?;
        self.records_known().await?;
        // The journal entry of an own attempt is finished with the resolution, in its batch:
        // the user decided, so it neither blocks another payment as one in progress nor is
        // resumed, and never handed off again (Paykit spec 7.2, "No second execution").
        // Read bound to its key and to `obligation`: an entry of another attempt, or of this
        // attempt on another claim, is a corrupt store, and nothing is written.
        let mut entry = self.journal_entry_on(&attempt, obligation).await?;
        let read = self.app.read_claim(obligation).await?;
        let (basis, op) = match read
            .as_ref()
            .and_then(|read| Some((&read.view, read.view.attempt(&attempt.to_bytes())?)))
        {
            Some((claim, held)) => {
                let basis = if held.owner == self.app_id() {
                    Basis::Owner
                } else {
                    Basis::Reconcile
                };
                // An offline payment's entry from before its recording is confirmed names no
                // deadline: the claim's is the one it recorded, as that confirmation takes it
                // ([`Paykit::record_offline_attempt`]).
                if let Some(own) = entry
                    .as_mut()
                    .filter(|e| basis == Basis::Owner && e.offline.is_some())
                {
                    own.deadline = claim.deadline;
                }
                let op = match resolution {
                    Resolution::Done => {
                        ClaimOp::done(*obligation, claim.step, attempt.to_bytes(), basis, None)?
                    }
                    Resolution::Unknown => {
                        ClaimOp::unknown(*obligation, claim.step, attempt.to_bytes())
                    }
                    Resolution::Failed => {
                        ClaimOp::failed(*obligation, claim.step, attempt.to_bytes())
                    }
                };
                (basis, Some(op))
            }
            // No claim shows the attempt, as after a provider loss or once the claim is gone
            // past its window: an own restored handoff still open stays "potentially paid",
            // and only a receipt or the user can resolve it (Paykit spec 7.2, 8.4). The user's
            // `done` or `failed` finishes its journal entry, `done` with the record's update,
            // and writes no claim entry, there being none to write on.
            None if resolution != Resolution::Unknown
                && entry.as_ref().is_some_and(|e| {
                    e.restored
                        && e.open()
                        && (e.may_have_handed_off() || e.stage == Stage::RailPaid)
                }) =>
            {
                (Basis::Owner, None)
            }
            // A restored handoff the method reported paid is never marked `unknown`: it
            // holds its proof (Paykit spec 7.2, "Failed means definitively not paid").
            None if entry
                .as_ref()
                .is_some_and(|e| e.restored && e.open() && e.rail_proof.is_some()) =>
            {
                return Err(Refusal::AlreadyPaid.into())
            }
            None => return Err(Refusal::NotFound.into()),
        };
        // An own payment the method reported made is never `failed` or `unknown`: either
        // would free the claim for a second payment, and its proof would never go (Paykit
        // spec 7.2, "Failed means definitively not paid"). It is resolved `done`, or by
        // [`Paykit::repair_activity_record`] once its record can be written.
        if resolution != Resolution::Done
            && basis == Basis::Owner
            && entry.as_ref().is_some_and(|e| e.rail_proof.is_some())
        {
            return Err(Refusal::AlreadyPaid.into());
        }
        // A payment this installation saw made by a strong source, whichever app made the
        // attempt, is never confirmed `failed` (Paykit spec 7.2, "Failed means definitively
        // not paid"; 8.3, `failed` releases). A weak sighting doesn't refuse it
        // ([`Paykit::paid_seen`]).
        if resolution == Resolution::Failed && self.paid_seen(&attempt).await?.is_some() {
            return Err(Refusal::AlreadyPaid.into());
        }
        if resolution == Resolution::Done {
            // An own payment the method reported paid: its outcome, with the proof.
            if let Some(mut paid) = entry
                .clone()
                .filter(|e| basis == Basis::Owner && e.stage == Stage::RailPaid)
            {
                return match on_heap(|| self.write_outcome(&mut paid, true, false)).await? {
                    Written::Done => Ok(()),
                    Written::Held => Err(Refusal::RecordHeld(
                        "the payment waits for an activity record it can update".into(),
                    )
                    .into()),
                    Written::Divergent(record) => {
                        Err(on_heap(|| self.divergent_refusal(record)).await?)
                    }
                    // Only a failure is refused this way; this writes a payment made.
                    Written::PaidSeen => Err(Refusal::AlreadyPaid.into()),
                    // Only a failure holds this way; this writes a payment made.
                    Written::Unsettled => Err(Refusal::AlreadyPaid.into()),
                };
            }
        }
        // The user's `done` on a payment this app may have handed off
        // ([`JournalEntry::may_have_handed_off`]) says it was made: the user's word stands
        // where the method's history would, so an acceptance the entry still owes goes
        // first, and the record places it (Paykit spec 7.2 step 2). One that can't be queued
        // now refuses the call with nothing written; the user tries again. The entry can't
        // wait in `AcceptanceOwed`: that stage holds a proof. An entry known unsubmitted, or
        // one the method reported failed, sends none.
        // The record `done` goes with is found first, and a value there only waiting for its
        // scope key refuses the call before anything is released: the acceptance goes only
        // with a `done` that can be written now.
        let done_target = match resolution {
            Resolution::Done => Some(
                self.done_target(obligation, &attempt, entry.as_ref())
                    .await?,
            ),
            _ => None,
        };
        if resolution == Resolution::Done && basis == Basis::Owner {
            if let Some(owed) = entry.as_mut().filter(|e| e.may_have_handed_off()) {
                if owed.owes_acceptance()? {
                    // A restored wait may have been handed off, so it reads as one that may
                    // have been: its staged flags no staged call can use are settled before
                    // the acceptance is journaled released, and the method's history still
                    // decides it (Paykit spec 7.2, "Starting to pay").
                    owed.clear_staged_commit();
                    self.release_acceptance(owed, None).await?;
                }
            }
        }
        let deadline = entry
            .as_ref()
            .map_or(ObligationDeadline::NotKnown, |e| own_deadline(e.deadline));
        let record_write = match &done_target {
            Some(target) => {
                Some(on_heap(|| self.done_record(target, &attempt, entry.as_ref())).await?)
            }
            None => None,
        };
        let on_claim = op.is_some();
        let mut batch = OpBatch::for_protocol(crate::protocol::BACKUP_NAME);
        if let Some(op) = op {
            batch = batch
                .op(op.kind())
                .obligation_deadline(*obligation, deadline);
        }
        if let Some(write) = record_write {
            batch = batch.entry(write);
        }
        // An Allowance ledger's outcome goes only beside the claim entry it records: a
        // ledger successor with no claim entry in its batch can't be verified again (Paykit
        // spec 8.3), as at a payment's outcome. With no claim, the reservation stays counted.
        if let Some(own) = entry
            .as_ref()
            .filter(|_| on_claim && basis == Basis::Owner && resolution != Resolution::Unknown)
        {
            batch = on_heap(|| self.executor_outcome(own, resolution == Resolution::Done, batch))
                .await?;
            // The ledger's read may have seen the payment made: it is never confirmed
            // `failed` (Paykit spec 7.2, "Failed means definitively not paid").
            if resolution == Resolution::Failed && self.paid_seen(&attempt).await?.is_some() {
                return Err(Refusal::AlreadyPaid.into());
            }
        }
        // The user's `done` on the claim carries the obligation's SETTLED mark, committed
        // only once the Dispatch applies it, so no crash after it leaves the obligation
        // unmarked; the answer's proof can only raise its bound, kept below (Paykit spec 7.2,
        // Kept proofs). Its bound is by the deadline the claim itself is pinned to, as read
        // above, whoever made the attempt and whether the journal holds it or not.
        if let Some(read) = read
            .as_ref()
            .filter(|_| on_claim && resolution == Resolution::Done)
        {
            batch = batch.local(
                self.settled_mark_with_done(obligation, read.view.deadline)
                    .await?,
            );
        }
        // With no claim entry, the journal keeps the user's `done` on the entry itself: no
        // payment of its obligation goes again while it is journaled (Paykit spec 8.4).
        if !on_claim && resolution == Resolution::Done {
            if let Some(entry) = entry.as_mut() {
                entry.user_paid = true;
            }
        }
        // With no claim entry, record or ledger write to make, only the journal changes:
        // the entry finishes locally.
        // The entry keeps how the user resolved it, in the journal copy the batch carries:
        // however that batch comes to apply, a later resume reads the resolution from the
        // entry, never a failure the user didn't state (Paykit spec 7.3).
        let resolved = match resolution {
            Resolution::Done => crate::journal::UserResolution::Done,
            Resolution::Unknown => crate::journal::UserResolution::Unknown,
            Resolution::Failed => crate::journal::UserResolution::Failed,
        };
        if batch.is_empty() {
            if let Some(entry) = entry.as_mut().filter(|e| e.open()) {
                let ask = entry.may_have_handed_off()
                    && entry.rail_proof.is_none()
                    && !entry.failed_by_method
                    && !entry.failed_before_call
                    && !entry.never_dispatched;
                entry.user_resolved = Some(resolved);
                entry.ask_method = ask;
                entry.end_unfunded();
                entry.enter_stage(Stage::Finished);
                if ask {
                    self.learn(entry, |facts| {
                        if facts.proof.is_none() && !facts.method_failed {
                            facts.ask_again = true;
                        }
                    })
                    .await?;
                } else {
                    self.set_stage(entry, Stage::Finished).await?;
                }
                self.mark_user_resolved_outcome(attempt, resolved).await?;
            }
            return Ok(());
        }
        let finished_here = entry.as_ref().is_some_and(|e| e.open());
        if let Some(entry) = entry.as_mut().filter(|e| e.open()) {
            // An attempt still waiting before its handoff ends there, journaled before the
            // batch goes, whatever the user resolved: this app never handed it off, so while
            // the batch is kept no staged call can fund it, and a resume writes it `failed`
            // if the batch never applies (Paykit spec 7.2, "Waiting before the handoff"). A
            // restored entry may have been funded by the original device after its backup:
            // it stays as it is, for the history to settle ([`Paykit::end_wait_unfunded`]).
            self.end_wait_unfunded(entry).await?;
            if resolution == Resolution::Failed {
                entry.end_before_the_call();
            }
            let ask = entry.may_have_handed_off()
                && entry.rail_proof.is_none()
                && !entry.failed_by_method
                && !entry.failed_before_call
                && !entry.never_dispatched;
            // The facts ask before the batch that journals the entry finished can apply, so
            // no crash leaves it finished with nothing asking ([`Paykit::keep_asking_method`]).
            if ask {
                self.keep_asking_method(&entry.attempt()?).await?;
            }
            entry.user_resolved = Some(resolved);
            entry.ask_method = ask;
            entry.end_unfunded();
            entry.enter_stage(Stage::Finished);
            batch = batch.local(self.journal_write(entry)?);
        }
        let applied = self.submit(batch).await?;
        if finished_here {
            self.mark_user_resolved_outcome(attempt, resolved).await?;
        }
        if let Some(own) = entry
            .as_ref()
            .filter(|_| on_claim && basis == Basis::Owner && resolution != Resolution::Unknown)
        {
            on_heap(|| self.keep_executor_reply(own, &applied.proofs)).await?;
        }
        // The user's `done` applied: its answer's SETTLED proof gives the obligation's mark
        // its exact bound now, not at the next read of the feed (Paykit spec 7.2, Kept
        // proofs). A batch kept unanswered or refused returns above and marks nothing. It
        // goes last: the `done` is applied and finished whatever happens here, so a failure
        // to keep the bound leaves only the bound, which the next read of the feed keeps, and
        // is not the call's.
        if on_claim && resolution == Resolution::Done {
            let _ = self.keep_settled_mark(obligation).await;
        }
        Ok(())
    }

    /// The payer's activity record a user's `done` without a proof updates
    /// ([`Paykit::done_record`]): the record of `obligation`, from the journal entry, the
    /// attempt of a payment without a request, or the request records this app holds.
    ///
    /// # Errors
    ///
    /// [`Refusal::RecordHeld`] when no record can be found; [`Refusal::NotNow`] naming the
    /// scope keys while the record's value is sealed under a key the app doesn't hold yet:
    /// it opens once the key comes, and is never written over meanwhile.
    async fn done_target(
        &mut self,
        obligation: &[u8; 32],
        attempt: &AttemptId,
        entry: Option<&JournalEntry>,
    ) -> Result<ActivityTarget> {
        let own = self.identity();
        let held =
            |why: &str| -> crate::error::PaykitError { Refusal::RecordHeld(why.into()).into() };
        let natural = match entry {
            Some(entry) => Some(entry.natural_key.clone()),
            None if *obligation == self.payment_obligation(attempt) => {
                Some(natural_key::payer_payment_record(&own, attempt))
            }
            None => {
                let records = self.payer_records().await?;
                self.obligations(&records)?
                    .into_iter()
                    .find(|o| o.claim_key == *obligation)
                    .and_then(|o| o.request_hash.map(|_| o.natural_key))
            }
        };
        let Some(natural) = natural else {
            return Err(held("no payer record names the obligation"));
        };
        let target = ActivityTarget::payer(natural);
        let key = self.activity_key(&target)?;
        if self
            .activity_write_base(&key)
            .await?
            .is_some_and(|r| crate::hold::awaits_key(&r.content))
        {
            return Err(crate::hold::value_awaits_key());
        }
        // A user's `done` by hand on a record paused after a view showed it divergent waits
        // for the user's confirmation of that record first (Paykit spec 6).
        Box::pin(self.refuse_while_paused(&[key])).await?;
        Ok(target)
    }

    /// The payer's activity record's update for a user's `done` without a proof (Paykit spec
    /// 7.2 step 3, as [`Paykit::resolve_attempt`] says) at `target` ([`Paykit::done_target`]):
    /// with the journaled acceptance placed and `status` `paid`, built on the version held, so
    /// `done` and the update are applied together or not at all. An absent or deleted record
    /// is rebuilt from `entry`; one that doesn't read, with no copy this app trusts, or one
    /// that can't be rebuilt, holds. A Billing Period also needs its signed proof:
    /// the period's status and its manual-only mark cannot show payment after claim expiry.
    async fn done_record(
        &mut self,
        target: &ActivityTarget,
        attempt: &AttemptId,
        entry: Option<&JournalEntry>,
    ) -> Result<(Vec<Condition>, OpKind)> {
        let held =
            |why: &str| -> crate::error::PaykitError { Refusal::RecordHeld(why.into()).into() };
        let key = self.activity_key(target)?;
        let current = self.activity_write_base(&key).await?;
        let read = match current.as_ref().map(|r| &r.content) {
            Some(RecordContent::Deleted)
                if entry.is_some_and(|entry| entry.billing_period.is_some()) =>
            {
                return Err(crate::requests::payment_history_lost().into())
            }
            None | Some(RecordContent::Deleted) => None,
            Some(_) => match self.read_activity(target, current.as_ref()) {
                Some(record) => Some(record),
                None => return Err(held("the record holds a value that doesn't read")),
            },
        };
        let mut record = match read {
            Some(record) => record,
            None => match entry.map(|e| self.rebuilt_record(e)).transpose()? {
                Some(record) => record,
                None => return Err(held("the record is gone, with nothing to rebuild it from")),
            },
        };
        if let Some(entry) = entry {
            self.place_acceptance(&mut record, entry)?;
        }
        let mut conditions = Vec::new();
        if let binding @ RecordBinding::Period { request_hash, .. } = record.binding()? {
            let parent = ActivityTarget::payer(natural_key::request_record(
                &record.counterparty,
                &request_hash,
            ));
            let parent_key = self.activity_key(&parent)?;
            // The `done` is conditioned on the parent request's record too: paused after a
            // view showed it divergent, it waits for the user's confirmation of that record
            // as well (Paykit spec 6).
            Box::pin(self.refuse_while_paused(&[parent_key])).await?;
            let base = self.activity_write_base(&parent_key).await?;
            let request = self.read_activity(&parent, base.as_ref());
            let proof = record.proof.as_ref().map(|stored| stored.body());
            if !matches!(proof, Some(Body::PaymentProof(proof)) if &proof.attempt_id == attempt)
                || !request.as_ref().is_some_and(|request| {
                    crate::periods::request_for_payment(request, &record, &binding).is_some()
                })
            {
                return Err(held("the Billing Period needs this attempt's proof and its signed request to record payment"));
            }
            conditions.push(self.app.record_condition(&parent_key).await?);
        }
        record.status = Some("paid".into());
        let value = record.to_json()?;
        Ok(self
            .app
            .record_op(&target.record_target(), Some(&value), conditions)
            .await?)
    }

    /// Paykit's reconciliation finished, with the user's confirmation (Dispatch spec 8.3,
    /// 12.4 step 2.4). It runs Paykit's own steps first ([`Paykit::prepare_end_reconcile`]),
    /// then ends reconcile mode.
    ///
    /// In an app that runs Paykit alone this is the whole confirmed end: Paykit's part ends
    /// ([`App::end_reconcile_for`](pubky_dispatch_client::app::App::end_reconcile_for)), and where the client refuses that for now, as while the
    /// continuity is unverified or after a restore whose own checks aren't done yet, the
    /// user's confirmation ends reconcile mode ([`App::end_reconcile`](pubky_dispatch_client::app::App::end_reconcile)).
    ///
    /// In an app that runs other protocols beside Paykit it ends Paykit's part only, and
    /// passes the client's refusal for now on: the user's confirmation ends the mode for
    /// every protocol at once, so it may go to the client only once every protocol's own
    /// steps ran. The host runs them, then makes that last step itself
    /// ([`Paykit::end_reconcile_every_protocol`]).
    ///
    /// Each step is safe to run again: a call stopped before its last write leaves reconcile
    /// mode on, and is made again. Payments still wait for a reconcile under `paykit_pay`
    /// that runs the payer pass, if none has yet; Paykit's payee side doesn't require that
    /// payer pass.
    ///
    /// # Errors
    ///
    /// As [`Paykit::prepare_end_reconcile`]; then the restore question still open
    /// ([`ClientRefusal::RestoreQuestionOpen`]), in or out of reconcile mode; then the
    /// client's: a provider loss's evidence upload still owed, and, in an app that runs other
    /// protocols, the refusal for now of Paykit's own end.
    pub async fn end_reconcile(&mut self, confirmed: UserConfirmed) -> Result<()> {
        self.prepare_end_reconcile().await?;
        if self
            .app
            .protocols()
            .names()
            .iter()
            .all(|name| name == crate::protocol::BACKUP_NAME)
        {
            return self.end_reconcile_every_protocol(confirmed).await;
        }
        self.refuse_while_restore_question_open().await?;
        self.payer_pass_answered().await?;
        Box::pin(self.app.end_reconcile_for(crate::protocol::BACKUP_NAME)).await?;
        self.sync_continuity();
        Ok(())
    }

    /// Every confirmed end refuses while the restore question is open, in or out of
    /// reconcile mode, as an attempt does (Dispatch spec 12.4). The user may end the mode
    /// before the restore's own checks finish; a later feed page can then open the question
    /// with the mode already off, where a protocol's own end in the client answers success
    /// without reading it.
    async fn refuse_while_restore_question_open(&mut self) -> Result<()> {
        if self.restore_question_open().await? {
            return Err(AppError::Refused(ClientRefusal::RestoreQuestionOpen).into());
        }
        Ok(())
    }

    /// Whether the restore question is open, read from the local state reloaded first, as a
    /// failed commit may have left it stale. Every end of reconcile mode asks this before it
    /// answers or ends anything, so a removed app is refused here ([`Paykit::refuse_removed`]):
    /// before the reload, which a failing store ends, and after it, which can show the removal.
    async fn restore_question_open(&mut self) -> Result<bool> {
        self.refuse_removed()?;
        self.app.pending_duty_events().await?;
        self.refuse_removed()?;
        Ok(!self.app.restore_question().is_empty())
    }

    /// Paykit's own steps before reconcile mode ends (Dispatch spec 12.4 step 2.4), ending
    /// nothing. A restore whose verdict Paykit hasn't taken counts as not clean; the re-send
    /// requests to open requests' counterparties are queued if [`Paykit::reconcile`] didn't
    /// queue them (Paykit spec 7.2), so a host that finishes without reconciling still asks
    /// once; and the left-out marks no entry stands behind go. Each step is safe to run
    /// again. Paykit's own restore-held messages aren't among them: a later
    /// [`Paykit::receive`] decides those (Paykit spec 7.2).
    ///
    /// # Errors
    ///
    /// Nothing ends while the asks can't be queued. Before the asks are queued the records
    /// are listed, as [`Paykit::reconcile`] lists them: while a change of the public
    /// endpoints saved earlier can't be told, the call ends there with the store's failure,
    /// an alarm or [`crate::Refusal::HeldForUser`] as itself, or otherwise with
    /// [`crate::Refusal::NotNow`] ([`crate::NotNowReason::EndpointChangeUntold`]).
    pub async fn prepare_end_reconcile(&mut self) -> Result<()> {
        // A delivery operation for the whole call (Paykit spec 8.1).
        let _delivery = self.delivery_operation();
        self.refresh_own()?;
        on_heap(|| self.first_read_before_writing()).await?;
        self.refresh_own()?;
        on_heap(|| self.before_reconcile_ends(false)).await
    }

    /// The steps of [`Paykit::prepare_end_reconcile`] after its first read, which
    /// [`Paykit::finish_reconcile`] runs too: `finishing`, over the records already listed.
    async fn before_reconcile_ends(&mut self, finishing: bool) -> Result<()> {
        if self.floor_write_is_kept().await? {
            return Err(crate::floor::unreadable_floor());
        }
        on_heap(|| self.restore_verdict_not_known_holds()).await?;
        let asks_owed = self
            .local_get::<RestoreHold>(key::RESTORE_HOLD)
            .await?
            .is_some_and(|hold| hold.asks_due());
        if asks_owed {
            if !finishing {
                self.list_records(crate::ListingRetry::EndReconcile).await?;
            }
            on_heap(|| self.queue_restore_asks()).await?;
            // Queued: what isn't sent now goes at the next receive.
            let _ = Box::pin(self.send_asks(&mut None)).await;
        }
        on_heap(|| self.drop_unbacked_left_out()).await
    }

    /// The last step of a confirmed end (Dispatch spec 8.3, 12.4 step 2.4): call it only
    /// once every registered protocol's own steps ran, Paykit's through
    /// [`Paykit::prepare_end_reconcile`]. Each protocol ends its part
    /// ([`App::end_reconcile_for`](pubky_dispatch_client::app::App::end_reconcile_for)); where the client refuses that for now, as while the
    /// continuity is unverified or after a restore whose own checks aren't done yet, the
    /// user's confirmation ends reconcile mode for every protocol at once
    /// ([`App::end_reconcile`](pubky_dispatch_client::app::App::end_reconcile)). Outside reconcile mode it changes nothing.
    ///
    /// # Errors
    ///
    /// The restore question still open ([`ClientRefusal::RestoreQuestionOpen`]), in or out
    /// of reconcile mode; then the client's: a provider loss's evidence upload still owed
    /// ([`ClientRefusal::NotNow`]), a store failure. A refusal, or a store failure known not
    /// to have applied, leaves reconcile mode as it was. A store failure whose outcome is
    /// unknown may have applied the last write and ended the mode: reload, and read the state
    /// again.
    pub async fn end_reconcile_every_protocol(&mut self, confirmed: UserConfirmed) -> Result<()> {
        self.refuse_while_restore_question_open().await?;
        self.payer_pass_answered().await?;
        let names = self.app.protocols().names();
        for name in &names {
            match Box::pin(self.app.end_reconcile_for(name)).await {
                Ok(_) => {}
                Err(AppError::Refused(ClientRefusal::NotNow(_))) => {
                    Box::pin(self.app.end_reconcile(confirmed)).await?;
                    break;
                }
                Err(error) => return Err(error.into()),
            }
        }
        self.sync_continuity();
        Ok(())
    }

    /// Finish Paykit's reconciliation by itself where nothing needs the user (Paykit spec
    /// 7.3; Dispatch spec 8.3, 12.4 step 2.4). It reconciles as [`Paykit::reconcile`] does,
    /// but over what the receives read: it never reads the feed or lists the records itself.
    /// Then it judges the state ([`ReconcileWait`]) and ends Paykit's part of reconcile mode
    /// with no confirmation only when nothing holds it. A host whose restore is unfinished
    /// calls it after each [`Paykit::receive`]:
    ///
    /// - [`ReconcileFinish::Done`]: Paykit's part is over, or there was nothing to finish
    ///   (outside reconcile mode, with no payer pass owed, it sends nothing). It carries the
    ///   report of the reconciliation it ran. Payments in doubt don't hold the end: from it
    ///   on, uncertainty is per obligation (Dispatch spec 12.4 step 2.4), each one held as
    ///   before until the user decides it ([`Paykit::resolve_attempt`]). A one-time
    ///   request's row shows it ([`crate::RequestStatus::MayBePaid`]), a Billing Period's
    ///   view too ([`crate::PeriodView::may_be_paid`]), and [`Paykit::reconcile`] lists the
    ///   ones in doubt again whenever the host asks. Payments resume once every protocol the
    ///   app runs has finished.
    /// - [`ReconcileFinish::Later`]: only this app's own next reads are missing: the
    ///   restore's first read, a read to the end of the feed, the records still listing, or
    ///   a provider loss's evidence upload. A call that finds one owed sends and changes
    ///   nothing. Call again after the next receive and show nothing.
    /// - [`ReconcileFinish::NeedsUser`]: the restore question, unverified continuity, a
    ///   record sealed under a key not held, or checks the client says only the user's
    ///   decision ends. Reconcile mode goes on; show [`ReconcileNeeds`]. The restore question is
    ///   asked in or out of reconcile mode, and is answered first
    ///   ([`Paykit::confirm_restored_registrations`]): every confirmed end refuses while it
    ///   is open. Answer anything else with the confirmed end: [`Paykit::end_reconcile`] in
    ///   an app that runs Paykit alone, and otherwise every protocol's own steps, then
    ///   [`Paykit::end_reconcile_every_protocol`].
    ///
    /// Each cause and its answer is [`ReconcileWait::answer`]. The answer comes from state
    /// only: a call that answers `Later` or `NeedsUser` leaves the next call the same answer
    /// until the state changes. It never ends another protocol's part, and it decides,
    /// acknowledges or clears nothing of a payment in doubt. A restore whose first read gave
    /// no verdict counts as not clean at the end, as at the confirmed end. It writes what
    /// [`Paykit::reconcile`] writes, but the payer pass's mark, which holds new payments
    /// after a restore, stays until this call answers `Done`, or until the confirmed end
    /// that answers a `NeedsUser` with the pass's report. `payer_skipped` asks nothing: it
    /// is set only for an app without `paykit_pay`.
    ///
    /// # Errors
    ///
    /// Transport, store, Dispatch and rail failures, alarms and
    /// [`crate::Refusal::HeldForUser`], as [`Paykit::reconcile`] returns them; never as
    /// `Later`. While the wallet is stopped, the client's own refusal, as from any other
    /// call, since no read ends the wait: [`ClientRefusal::Stopped`],
    /// [`ClientRefusal::Left`], [`ClientRefusal::Gone`] for an app the Dispatch no longer
    /// takes or whose account is gone, [`ClientRefusal::RecoveryRequired`]; and
    /// [`crate::Refusal::AppRemoved`] for one its signer removed. While the certificate held is
    /// one Paykit refuses, [`crate::Refusal::CertificateRefused`].
    ///
    /// Neither an error nor a `NeedsUser` ends reconcile mode, but the reconciliation and
    /// Paykit's own steps before the end ([`Paykit::prepare_end_reconcile`]) may have run by
    /// then: a restore with no verdict counts as not clean, and its re-send requests are
    /// queued, once. They come before the end since a stop after an end without them would
    /// lose the re-send requests. The confirmed end runs the same steps, and each is safe to
    /// run again.
    ///
    /// [`crate::Refusal::NotNow`] where the next reads may not end the wait: once several
    /// reads in a row stopped short of the feed, as while the app's own entry at its Dispatch
    /// doesn't verify or `identity.json` lists a renewed certificate the app refused
    /// ([`crate::NotNowReason::RecordsNotListed`], [`crate::NotNowReason::ReadAgain`]), and
    /// while a scope key isn't stored yet ([`crate::NotNowReason::ScopeKeysAwaited`],
    /// [`crate::NotNowReason::ValueAwaitsKey`]). Nothing ended, payments stay refused, and
    /// there is nothing to ask the user: call again after a later receive. It answers by
    /// itself once what is missing is there.
    pub async fn finish_reconcile(&mut self) -> Result<ReconcileFinish> {
        // A delivery operation for the whole call (Paykit spec 8.1).
        let _delivery = self.delivery_operation();
        on_heap(|| self.finish_reconcile_inner()).await
    }

    async fn finish_reconcile_inner(&mut self) -> Result<ReconcileFinish> {
        let question = self.restore_question_open().await?;
        self.refuse_while_stopped().await?;
        if question {
            return Ok(self.answer(ReconcileWait::RestoreQuestion, None));
        }
        let pass_owed = self.holds("paykit_pay") && self.payer_pass_owed().await?;
        if !self.app.reconcile_mode() && !pass_owed {
            // An end whose store failure left unknown that it applied is found over here.
            self.sync_continuity();
            return Ok(ReconcileFinish::Done(None));
        }
        // Before a read is waited for: none ends a wait under a certificate Paykit refuses.
        self.refresh_own()?;
        if let Some(wait) = self.wait_before_finishing(false).await? {
            return Ok(self.answer(wait, None));
        }
        if self.app.listing_owed().await? || self.unlisted().await?.is_some() {
            self.refuse_while_reads_fall_short().await?;
            return Ok(self.answer(ReconcileWait::ListingOwed, None));
        }
        let report = match self.reconcile_inner(true).await {
            Ok(report) => report,
            Err(error) => {
                let wait = self.refusal_wait(error).await?;
                return Ok(self.answer(wait, None));
            }
        };
        let wait = match self.report_wait(&report).await? {
            Some(wait) => Some(wait),
            None => self.reconcile_wait().await?,
        };
        if let Some(wait) = wait {
            return self.answer_with(wait, report).await;
        }
        if let Err(error) = on_heap(|| self.before_reconcile_ends(true)).await {
            let wait = self.refusal_wait(error).await?;
            return self.answer_with(wait, report).await;
        }
        match Box::pin(self.app.end_reconcile_for(crate::protocol::BACKUP_NAME)).await {
            Ok(_) => {
                self.sync_continuity();
                // After the end: a stop between the two leaves the mark, and the next finish
                // runs the pass again and answers `Done` with its report.
                if !report.payer_skipped {
                    self.payer_pass_ran().await?;
                }
                Ok(ReconcileFinish::Done(Some(report)))
            }
            Err(error) => {
                let wait = self.refusal_wait(error.into()).await?;
                self.answer_with(wait, report).await
            }
        }
    }

    /// What answers a finish before it does anything, so that it never makes a read itself:
    /// the restore question, in or out of reconcile mode, as every confirmed end refuses
    /// then; then a read of this app's still owed, whatever else would ask the user. Only
    /// another protocol's end with `protocol_key_missing` comes before the end of the feed
    /// once the reads wait for a scope key: they get no further without it, and the key is
    /// what it asks about.
    ///
    /// # Errors
    ///
    /// A refusal for now while the reads keep stopping short of the feed
    /// ([`Paykit::refuse_while_reads_fall_short`]).
    async fn wait_before_finishing(
        &mut self,
        protocol_key_missing: bool,
    ) -> Result<Option<ReconcileWait>> {
        if !self.app.restore_question().is_empty() {
            return Ok(Some(ReconcileWait::RestoreQuestion));
        }
        let wait = self
            .reconcile_waits()
            .await?
            .into_iter()
            .find(|wait| wait.answer() == ReconcileAnswer::Later);
        match wait {
            Some(ReconcileWait::FeedEndUnread)
                if protocol_key_missing && self.feed_reads().key_awaited =>
            {
                Ok(Some(ReconcileWait::ProtocolKeyNotHeld))
            }
            Some(wait) => {
                self.refuse_while_reads_fall_short().await?;
                Ok(Some(wait))
            }
            None => Ok(None),
        }
    }

    /// Refused for now once [`READS_SHORT_OF_FEED`] reads in a row stopped short of the feed,
    /// so that a wait the next reads may never end isn't answered as [`ReconcileFinish::Later`].
    /// The client lists the shared records before the feed, and only once its own entry at the
    /// Dispatch shows the certificate it holds. While that entry doesn't verify, or while
    /// `identity.json` lists a renewed certificate the app refused, no read completes that
    /// listing (Dispatch spec 4.2, 12.4). Nor does one while a scope key is missing, until the
    /// signer stores it (Dispatch spec 3.5). Nothing ends meanwhile, as the unread feed may
    /// show payments of this app's made since the backup; a read that gets to the feed clears
    /// this.
    ///
    /// # Errors
    ///
    /// [`crate::Refusal::NotNow`], naming what is missing: the scope keys, the listing, or
    /// otherwise the rest of the feed.
    async fn refuse_while_reads_fall_short(&self) -> Result<()> {
        let reads = self.feed_reads();
        if reads.short < READS_SHORT_OF_FEED {
            return Ok(());
        }
        if reads.key_awaited {
            return Err(crate::hold::keys_awaited());
        }
        if self.app.listing_owed().await? {
            return Err(crate::hold::unlisted());
        }
        Err(Refusal::NotNow(crate::NotNowReason::ReadAgain(
            "Dispatch spec 8.3, 12.4: the app's reads stop before the end of its feed",
        ))
        .into())
    }

    /// Refused with the client's own refusal while the wallet is stopped: an alarm, an app
    /// that left, that the Dispatch no longer takes or whose account is gone, or a recovery its
    /// provider requires (Dispatch spec 3.6, 12.2, 12.3, 12.7).
    async fn refuse_while_stopped(&mut self) -> Result<()> {
        // The client tells a removed app, or a gone account, only by refusing a call. This one
        // reads its local state alone.
        let read = self.app.held_record_edit(PROTOCOL_NAME).await;
        let refused = read.err().map(PaykitError::from);
        let question = |stop: &PaykitError| {
            matches!(
                stop,
                PaykitError::Client(AppError::Refused(ClientRefusal::RestoreQuestionOpen))
            )
        };
        match [refused, self.held_stop()]
            .into_iter()
            .flatten()
            .find(|stop| stops_resume(stop) && !question(stop))
        {
            Some(stop) => Err(stop),
            None => Ok(()),
        }
    }

    /// What in a finished reconciliation, and in Paykit's state after it, holds Paykit's
    /// end: the first cause found whose answer isn't [`ReconcileAnswer::Ends`].
    async fn report_wait(&mut self, report: &ReconcileReport) -> Result<Option<ReconcileWait>> {
        let mut found = Vec::new();
        if !report.doubtful.is_empty() {
            found.push(ReconcileWait::PaymentInDoubt);
        }
        let outcome_open = report.resolved.iter().any(|outcome| {
            matches!(
                outcome,
                PayOutcome::Pending { .. }
                    | PayOutcome::Uncertain { .. }
                    | PayOutcome::PaidOutcomeUnwritten { .. }
                    | PayOutcome::RecordHeld { .. }
                    | PayOutcome::RecordDivergent { .. }
            )
        });
        if outcome_open
            || self
                .journal_and_loose_facts()
                .await?
                .0
                .iter()
                .any(|(entry, _)| entry.open())
        {
            found.push(ReconcileWait::PaymentOpen);
        }
        if self.read_records_await_key().await? {
            found.push(ReconcileWait::RecordAwaitsKey);
        }
        // An unreadable floor is a wait of its own, which `before_reconcile_ends` returns.
        let open = self
            .local_get::<RestoreHold>(key::RESTORE_HOLD)
            .await?
            .is_some_and(|hold| hold.verdict == crate::hold::RestoreVerdict::Open);
        if open && !self.floor_write_is_kept().await? {
            found.push(ReconcileWait::VerdictUnsettled);
        }
        Ok(found
            .into_iter()
            .find(|wait| wait.answer() != ReconcileAnswer::Ends))
    }

    /// The first of [`Paykit::reconcile_waits`] that holds the end: `None` when none does.
    async fn reconcile_wait(&self) -> Result<Option<ReconcileWait>> {
        Ok(self
            .reconcile_waits()
            .await?
            .into_iter()
            .find(|wait| wait.answer() != ReconcileAnswer::Ends))
    }

    /// What in the client's state, and in this load's reads, bears on any protocol's own end
    /// of reconcile mode now (Dispatch spec 8.3, 12.4 step 2.4, 12.6).
    async fn reconcile_waits(&self) -> Result<Vec<ReconcileWait>> {
        use pubky_dispatch_client::app::RecoveryStep;
        let mut found = Vec::new();
        if !self.app.restore_question().is_empty() {
            found.push(ReconcileWait::RestoreQuestion);
        }
        if self.app.chain_gap() {
            found.push(ReconcileWait::ContinuityUnverified);
        }
        if self.app.reconcile_mode() {
            if self
                .app
                .recovery_info()
                .await?
                .is_some_and(|info| info.step <= RecoveryStep::Upload)
            {
                found.push(ReconcileWait::UploadOwed);
            }
            if self.first_read_pending() {
                found.push(ReconcileWait::FirstReadOwed);
            }
            if !self.feed_reads().at_end {
                found.push(ReconcileWait::FeedEndUnread);
            }
        }
        Ok(found)
    }

    /// The cause of a refusal met while finishing: the state's own cause first, then the
    /// refusal's. Anything but a refusal for now or the restore question stays an error,
    /// whatever the state. So does a refusal for a scope key not stored yet, when the state
    /// shows no cause: the signer ends that wait, not this app's reads.
    async fn refusal_wait(&self, error: PaykitError) -> Result<ReconcileWait> {
        let own = match &error {
            PaykitError::Refused(Refusal::NotNow(
                crate::NotNowReason::ScopeKeysAwaited | crate::NotNowReason::ValueAwaitsKey,
            )) => None,
            PaykitError::Refused(Refusal::NotNow(_)) => Some(ReconcileWait::CheckPending),
            PaykitError::Client(AppError::Refused(ClientRefusal::RestoreQuestionOpen)) => {
                Some(ReconcileWait::RestoreQuestion)
            }
            PaykitError::Client(AppError::Refused(ClientRefusal::NotNow(_))) => {
                Some(ReconcileWait::ClientHolds)
            }
            _ => return Err(error),
        };
        self.reconcile_wait().await?.or(own).ok_or(error)
    }

    /// [`Paykit::answer`] over the reconciliation's `report`. One that hands the host the
    /// report of a payer pass says so in the pass's mark ([`Paykit::payer_pass_told`]).
    async fn answer_with(
        &mut self,
        wait: ReconcileWait,
        report: ReconcileReport,
    ) -> Result<ReconcileFinish> {
        if wait.answer() == ReconcileAnswer::NeedsUser && !report.payer_skipped {
            self.payer_pass_told().await?;
        }
        Ok(self.answer(wait, Some(report)))
    }

    /// The answer for `wait`, with the client's flags as they stand now.
    fn answer(&self, wait: ReconcileWait, report: Option<ReconcileReport>) -> ReconcileFinish {
        if wait.answer() != ReconcileAnswer::NeedsUser {
            return ReconcileFinish::Later;
        }
        ReconcileFinish::NeedsUser(ReconcileNeeds {
            cause: wait,
            report,
            restore_question: !self.app.restore_question().is_empty(),
            continuity_unverified: self.app.chain_gap(),
        })
    }

    /// For a host that finishes another protocol's part of reconcile mode by itself (as
    /// `swap`'s, Dispatch spec 12.4 step 2.4): the answer that holds its end, judged as
    /// [`Paykit::finish_reconcile`] judges Paykit's, or `None` when its end may go. Call it
    /// once the protocol's records were read, and on `None` end with
    /// [`Paykit::end_protocol_reconcile`]; release what the restore held of the protocol's
    /// only once that answers `Done`. It sends and changes nothing. Beside the causes every
    /// protocol shares, it holds the end while the certificate lacks `scope` or its current
    /// key ([`ReconcileWait::ProtocolKeyNotHeld`]), while a listing is owed
    /// ([`ReconcileWait::ListingOwed`]), and while a record of `collection` is sealed under
    /// a key not held ([`ReconcileWait::ProtocolRecordAwaitsKey`]).
    ///
    /// # Errors
    ///
    /// As [`Paykit::finish_reconcile`].
    pub async fn protocol_reconcile_held(
        &mut self,
        scope: &str,
        collection: &str,
    ) -> Result<Option<ReconcileFinish>> {
        let question = self.restore_question_open().await?;
        self.refuse_while_stopped().await?;
        if !question && !self.app.reconcile_mode() {
            return Ok(None);
        }
        let epoch = self.app.data_epoch();
        let key_held =
            self.app.cert().holds_scope(scope) && self.app.scope_key(epoch, scope).is_some();
        let mut wait = self.wait_before_finishing(!key_held).await?;
        if wait.is_none() {
            wait = self.reconcile_wait().await?;
        }
        if wait.is_none() {
            wait = if !key_held {
                Some(ReconcileWait::ProtocolKeyNotHeld)
            } else if self.app.listing_owed().await? {
                self.refuse_while_reads_fall_short().await?;
                Some(ReconcileWait::ListingOwed)
            } else if self.collection_awaits_key(collection).await? {
                Some(ReconcileWait::ProtocolRecordAwaitsKey)
            } else {
                None
            };
        }
        Ok(wait.map(|wait| self.answer(wait, None)))
    }

    /// End `protocol`'s part of reconcile mode with no confirmation, once
    /// [`Paykit::protocol_reconcile_held`] answered `None` (Dispatch spec 12.4 step 2.4). A
    /// refusal is answered as [`Paykit::finish_reconcile`] answers one, and nothing ended.
    /// Outside reconcile mode, or with the protocol's part already ended, it answers `Done`
    /// again, so a host stopped after it calls once more to run what follows the end. An open
    /// restore question holds it too, in or out of reconcile mode, where the client's own end
    /// answers success without reading it (Dispatch spec 12.4).
    ///
    /// # Errors
    ///
    /// [`crate::Refusal::AppRemoved`] in a removed app; a store failure, and any client error
    /// other than a refusal for now.
    pub async fn end_protocol_reconcile(&mut self, protocol: &str) -> Result<ReconcileFinish> {
        if self.restore_question_open().await? {
            return Ok(self.answer(ReconcileWait::RestoreQuestion, None));
        }
        match Box::pin(self.app.end_reconcile_for(protocol)).await {
            Ok(_) => {
                self.sync_continuity();
                Ok(ReconcileFinish::Done(None))
            }
            Err(error) => {
                let wait = self.refusal_wait(error.into()).await?;
                Ok(self.answer(wait, None))
            }
        }
    }
}

/// The answer of [`Paykit::finish_reconcile`] (Paykit spec 7.3; Dispatch spec 12.4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReconcileFinish {
    /// This protocol's part of reconcile mode is over, or there was nothing to finish.
    /// Payments resume once every protocol the app runs has finished. With the
    /// reconciliation's report when this call ran one: its payments in doubt stay held, each
    /// on its own obligation, until the user decides it ([`Paykit::resolve_attempt`]); the
    /// host may show them, as information, and nothing asks for them now.
    Done(Option<ReconcileReport>),
    /// Only this app's own next reads are missing. Nothing ended: call again after the next
    /// receive, and show nothing. A wait those reads may not end is a refusal for now
    /// instead ([`crate::Refusal::NotNow`]).
    Later,
    /// Something the user is shown or that needs someone to act. Reconcile mode goes on,
    /// though Paykit's own steps before the end may have run ([`Paykit::finish_reconcile`]):
    /// show it, and answer it with the confirmed end ([`Paykit::end_reconcile`]), an open
    /// restore question first.
    NeedsUser(ReconcileNeeds),
}

/// What a cause found while finishing does to the end ([`ReconcileWait::answer`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReconcileAnswer {
    /// The end goes on: the cause stays with its own obligation or record.
    Ends,
    /// The end waits for this app's own next reads.
    Later,
    /// The end waits for the user's confirmed end.
    NeedsUser,
}

/// A cause the finish judges, each with its answer ([`ReconcileWait::answer`]): the one
/// judge of [`Paykit::finish_reconcile`] and [`Paykit::protocol_reconcile_held`] (Paykit
/// spec 7.3; Dispatch spec 8.3, 12.4, 12.6). Each `Later` cause names the read of this
/// app's that ends it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ReconcileWait {
    /// The restore question is open (Dispatch spec 12.4).
    RestoreQuestion,
    /// The continuity can't be verified; only the user's decision ends reconcile mode
    /// (Dispatch spec 8.3).
    ContinuityUnverified,
    /// The report holds a payment in doubt, after a provider loss included
    /// ([`ReconcileReport::doubtful`]). Uncertainty is per obligation from the end on
    /// (Dispatch spec 12.4 step 2.4): each stays held on its own.
    PaymentInDoubt,
    /// An own payment is still open: a journal entry not finished, or an outcome that
    /// leaves its attempt open. It stays held on its own obligation.
    PaymentOpen,
    /// A record the app's certificate reads, in any of Paykit's collections, is sealed under
    /// a scope key the app doesn't hold, so what it says of a payment can't be read.
    RecordAwaitsKey,
    /// The restore's first read gave Paykit no verdict, as when the device clock stepped
    /// back behind the restore: no later read gives one, so the end counts the restore as
    /// not clean, as the confirmed end does.
    VerdictUnsettled,
    /// The client refuses the end for now with none of the other causes, after a read to
    /// the end of the feed: only the user's decision ends the mode then (Dispatch spec
    /// 12.4).
    ClientHolds,
    /// The certificate lacks the protocol's scope or its current key.
    ProtocolKeyNotHeld,
    /// A record of the protocol's collection is sealed under a key not held.
    ProtocolRecordAwaitsKey,
    /// A provider loss's evidence upload is owed; the next read makes it (Dispatch spec
    /// 12.6 step 3).
    UploadOwed,
    /// The restore's first read is owed; the next receive makes it.
    FirstReadOwed,
    /// This load's last read didn't get to the end of the feed, or none was made since a
    /// provider loss was followed; the next read that does ends it.
    FeedEndUnread,
    /// A listing of the shared records is owed; the next reads make it.
    ListingOwed,
    /// A Paykit check is refused for now ([`crate::Refusal::NotNow`]): records still
    /// listing, a change not told yet or the floor unreadable; the next receive goes on
    /// with it.
    CheckPending,
}

impl ReconcileWait {
    /// What the cause does to the end: one line per cause.
    pub fn answer(self) -> ReconcileAnswer {
        match self {
            Self::RestoreQuestion => ReconcileAnswer::NeedsUser,
            Self::ContinuityUnverified => ReconcileAnswer::NeedsUser,
            Self::PaymentInDoubt => ReconcileAnswer::Ends,
            Self::PaymentOpen => ReconcileAnswer::Ends,
            Self::RecordAwaitsKey => ReconcileAnswer::NeedsUser,
            Self::VerdictUnsettled => ReconcileAnswer::Ends,
            Self::ClientHolds => ReconcileAnswer::NeedsUser,
            Self::ProtocolKeyNotHeld => ReconcileAnswer::NeedsUser,
            Self::ProtocolRecordAwaitsKey => ReconcileAnswer::NeedsUser,
            Self::UploadOwed => ReconcileAnswer::Later,
            Self::FirstReadOwed => ReconcileAnswer::Later,
            Self::FeedEndUnread => ReconcileAnswer::Later,
            Self::ListingOwed => ReconcileAnswer::Later,
            Self::CheckPending => ReconcileAnswer::Later,
        }
    }
}

/// What [`ReconcileFinish::NeedsUser`] asks the user about.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ReconcileNeeds {
    /// What holds the end.
    pub cause: ReconcileWait,
    /// The reconciliation's report, with the payments in doubt. `None` when the finish
    /// stopped before a report, and for another protocol's finish.
    pub report: Option<ReconcileReport>,
    /// The restore question is open: the user answers it first
    /// (`App::confirm_restored_registrations`; Dispatch spec 12.4).
    pub restore_question: bool,
    /// The continuity can't be verified: only the user's decision ends reconcile mode
    /// (Dispatch spec 8.3).
    pub continuity_unverified: bool,
}
