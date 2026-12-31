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
//! entry rebuilt from the records for an outcome that can be reported, and for a payment
//! still running, or one the method can't answer for now, that a later answer can finish: each
//! later resume asks again, and every other payment goes on. Any other unresolved history
//! writes no entry. One whose destination the records can't tell, and so whose proof can't be
//! written, has none either and stays doubtful, a reported failure too, since a payment that
//! completed after all couldn't be reported for it. What nothing can tell stays doubtful,
//! "may be paid", for the user: [`Paykit::resolve_attempt`] writes the user's choice (`done`
//! basis `reconcile`, `unknown`, or `failed`).
//! [`Paykit::finish_reconcile`] ends Paykit's part; the app stays in reconcile mode until its
//! other protocols complete theirs.
//!
//! After a provider loss, a reconcile also lists each one-time request, and each Billing
//! Period of a subscription that may have been attempted, of the payer's records still in
//! doubt from before the loss ([`Doubtful::before_loss`], Paykit spec 7.3, "After a
//! provider loss"), with no attempt when the new service holds none. A SETTLED claim
//! resolves the doubt. The user can pay either by hand over the doubt, or state that a
//! one-time request wasn't paid before that loss ([`Paykit::confirm_not_paid_before_loss`]).
//!
//! The payer pass, the reading of the payer's obligations above, needs `paykit_pay`: without it the
//! Dispatch answers no claim read. After a restore, no new attempt is made and nothing is
//! handed off until a reconcile under `paykit_pay` has run it, even once reconcile mode has ended,
//! since only it finds the attempts made after the backup ([`ReconcileReport::payer_skipped`]).
//!
//! Only the payee's yes counts: a receipt settles an attempt; nothing from the payee shows an
//! attempt wasn't paid (Paykit spec 7.3).

use std::collections::{BTreeMap, HashMap, HashSet};

use paykit_lib::app_record::PROTOCOL_NAME;
use paykit_lib::bodies::RequestDestination;
use paykit_lib::collections::Collection;
use paykit_lib::derive::natural_key;
use paykit_lib::periods::{BillingPeriod, PeriodRef};
use paykit_lib::records::{ActivityRecord, ActivitySide, DestinationSource, RecordBinding};
use paykit_lib::{AttemptId, Body};
use pubky_dispatch_client::app::{
    claim_conflict, AppError, ClaimLookup, ClaimOp, ClaimRead, Initiator, ObligationDeadline,
    OpBatch, Refusal as ClientRefusal, UserConfirmed,
};
use pubky_dispatch_core::claims::{Basis, ClaimStatus, Outcome};
use pubky_dispatch_core::http::ErrorCode;
use pubky_dispatch_core::ops::{Condition, OpKind};

use crate::activity::ActivityTarget;
use crate::destination::Carrier;
use crate::error::{PaykitError, Refusal, Result};
use crate::heap::on_heap;
use crate::hold::RestoreHold;
use crate::journal::{Destination, JournalEntry, KeptAmount, KeptPeriod, Stage};
use crate::pay::{
    history_vouches, own_deadline, stops_resume, unless_stop, PayOutcome, Verdict, Written,
};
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

/// How often a Billing Period's `done` by the user is written over records other own writes
/// move meanwhile ([`Paykit::resolve_attempt`]).
const DONE_TRIES: usize = 3;

/// The reason of a [`Refusal::NotNow`] for the user's `done` of an attempt no claim shows,
/// while the claim shows one open that this installation doesn't hold.
const ANOTHER_APP_IS_PAYING: &str =
    "Paykit spec 7.2: another app's attempt to pay the same is open, and may still pay";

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
    /// The attempts in doubt: `unknown`, or open and orphaned or unresolved here, or this
    /// app's own that a restore left in doubt and no claim lists. Empty for an obligation in
    /// doubt only after a provider loss ([`Doubtful::before_loss`]): the attempts the old
    /// service took don't reach the new one.
    pub attempts: Vec<AttemptId>,
    /// The payee, when the app's records name the obligation.
    pub payee: Option<[u8; 32]>,
    /// The request, when there is one.
    pub request_hash: Option<[u8; 32]>,
    /// The obligation is in doubt after a provider loss (Paykit spec 7.3, "After a provider
    /// loss"): a one-time request, or a Billing Period, payable before the loss, whose claim at
    /// the new service isn't SETTLED, so another own app, or this one, may have paid it at
    /// the old service. It is listed as [`crate::RequestStatus::MayBePaid`] shows the
    /// request, until its claim shows it SETTLED, the user states that a one-time request
    /// wasn't paid before the loss, or, for a Billing Period that starts at or after the end of
    /// the loss's window, the user confirms the subscription by paying one of its periods over
    /// the doubt. The host shows the user that it may already be paid, or
    /// cancelled by the payee since; the user pays it by hand over the doubt
    /// ([`crate::PayOptions::with_may_be_paid_confirmed`], with the doubt
    /// [`Paykit::pay_request`] or [`Paykit::pay_period`] refuses it with) or states that a
    /// one-time request wasn't paid ([`Paykit::confirm_not_paid_before_loss`], with this
    /// loss). A newer loss lists it again, under that loss. `None` for an obligation no
    /// provider loss leaves in doubt.
    pub before_loss: Option<crate::LossBoundary>,
}

/// What a reconciliation did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ReconcileReport {
    /// The outcomes of the payments it finished.
    pub resolved: Vec<PayOutcome>,
    /// What stays doubtful, for the user: the attempts nothing here could resolve, and the
    /// obligations a provider loss leaves in doubt ([`Doubtful::before_loss`]). An attempt a
    /// restore left open isn't listed once another one settled its obligation: that is paid,
    /// so nothing is left for the user to decide. [`Paykit::payments`] still shows the attempt,
    /// and a resume still asks the payment method about it.
    pub doubtful: Vec<Doubtful>,
    /// The payer pass was skipped, the certificate lacking `paykit_pay`: the payer's obligations
    /// weren't read, so `doubtful` holds only the client's own doubtful claims, and none a
    /// provider loss leaves in doubt. After a restore, no new attempt is made until a
    /// reconcile under `paykit_pay` runs the pass, also after reconcile mode ended.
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

impl ClaimSeen {
    fn of(read: &ClaimRead) -> Self {
        Self {
            settled: read.view.status == ClaimStatus::Settled,
            attempts: read.view.attempts.iter().map(|a| a.attempt_id).collect(),
        }
    }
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
        // Each request by its payee and hash, the first record that holds it.
        let mut requests = HashMap::new();
        if !periods.is_empty() {
            for record in records {
                if let Some((stored, body)) = request_of(record) {
                    requests
                        .entry((record.counterparty, stored.hash()))
                        .or_insert((record, body));
                }
            }
        }
        for (payee, request_hash, start) in periods {
            // The period of a request the app holds, by its recurrence; a start that names
            // no Billing Period of it is no period's (Paykit wire 5.3).
            let Some(&(record, body)) = requests.get(&(payee, request_hash)) else {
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
            // By the note in the request's record too (Paykit spec 6.1, "Paid periods").
            Some(period) if record.paid_periods.notes(period.start_secs()) => true,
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
                Initiator::User,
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
        let mut out = Vec::new();
        for held in self
            .app
            .records_of(Collection::PayerActivity.name())
            .await?
        {
            if let Some(record) = self.bind_held(&held, ActivitySide::Payer, None) {
                out.push((held.key, record));
            }
        }
        Ok(out)
    }

    /// Reconcile (Paykit spec 7.3, Dispatch spec 12.4): read the records again, finish the
    /// journal's payments, resolve the own open attempts the payment method's history can,
    /// and report what stays doubtful. An own attempt the journal lacks that was marked `failed`
    /// has its proof sent too, once the method's own answer to its handoff says it was paid
    /// ([`crate::Rail::handoff_answer`]). Of the messages queued it sends only those of these
    /// payments, as [`Paykit::resume_payments`]; the re-send requests after a restore go with
    /// the next [`Paykit::receive`]. The app stays in reconcile mode until
    /// [`Paykit::finish_reconcile`] ends it.
    ///
    /// # Errors
    ///
    /// Returns [`crate::Refusal::NotNow`] while more collection pages remain or a wider
    /// certificate's scope keys are missing. Call again to continue the listing. The payer
    /// pass needs the keys to read every obligation. [`Paykit::resume_payments`] can still
    /// finish payments already handed off. Client and rail errors propagate to the caller, but
    /// for a failure that holds one payment alone, such as a method that can't answer for it
    /// ([`RailError`](crate::RailError)): that payment stays as it is, reported in doubt where a
    /// restore left it so, and the rest is reconciled. [`Paykit::resume_payments`] tries it
    /// again and returns a failure that no later try passes by itself.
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
        // asked to re-send from the backup's cursor time, once (`hold.rs`, Paykit spec 7.2).
        // Only queued: the next receive sends them, so the reconciliation waits for none of
        // these counterparties. The hold read here also supplies the restore provenance below.
        let restore_hold = self.local_get::<RestoreHold>(key::RESTORE_HOLD).await?;
        if restore_hold.as_ref().is_some_and(RestoreHold::asks_due) {
            on_heap(|| self.queue_restore_asks()).await?;
        }
        let payer_pass = self.holds("paykit_pay");
        // A failure of one entry's step holds that entry alone, whether or not a later try can
        // pass it: the pass goes on for every other payment, and the host learns the reason
        // from its own next resume.
        let _ = self.resume_each_entry().await?;
        let mut report = ReconcileReport {
            resolved: Vec::new(),
            doubtful: Vec::new(),
            payer_skipped: !payer_pass,
        };
        // The journal, and the facts no entry holds, whose doubts this pass may retire.
        let (journal, loose) = self.journal_and_loose_facts().await?;
        let journal: Vec<JournalEntry> = journal.into_iter().map(|(entry, _)| entry).collect();
        self.check_journal_rows(&journal).await?;
        let journaled: HashSet<[u8; 16]> = journal
            .iter()
            .filter(|e| e.open())
            .filter_map(|e| e.attempt().ok().map(AttemptId::to_bytes))
            .collect();
        let restored_uncertain: HashSet<[u8; 16]> = journal
            .iter()
            .filter(|e| e.left_in_doubt_by_restore())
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
            || self.payer_pass_owed().await?
            || self.payer_pass_due_again().await?;
        let declaration = self.rail.declaration();
        // Each claim this pass read, for the doubts it may retire.
        let mut claims_read: HashMap<[u8; 32], Option<ClaimSeen>> = HashMap::new();
        // The claims are read together, before any is judged. From then on
        // ([`Paykit::claim_in`]):
        //
        // - a finished claim is taken as read: SETTLED never goes back (Dispatch spec 10.2);
        // - so is a claim that wasn't there: only an `attempt` creates one, and the pass makes
        //   none. One in a batch kept from before, which a write here may send, is in the
        //   journal, and a payment reads its claim itself before its `attempt` (Paykit spec 7.2);
        // - an unfinished claim is read again once the pass asked the method or wrote
        //   something: that takes time, and a write may send such a batch first. Until then
        //   only local work came after the read;
        // - a claim the call didn't reach in its time says nothing: it is read at its turn.
        let obligations = self.obligations(&records)?;
        let claims = self.claims_of(&obligations).await?;
        let mut asked_or_written = false;
        for obligation in obligations {
            let mut read = self
                .claim_in(&claims, &obligation.claim_key, asked_or_written)
                .await?;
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
                    && matches!(self.own_answer(id, me).1, Some(Ok(RailOutcome::Paid(_))));
                if !open && !paid_after_failure {
                    continue;
                }
                if journaled.contains(&attempt.attempt_id) {
                    if restored_uncertain.contains(&attempt.attempt_id) {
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
                    // Every outcome written below follows this question, so the flag is set
                    // for both here, before either.
                    asked_or_written = true;
                    let (verdict, unanswered) = match self
                        .verdict(id, me, &obligation.claim_key, restored, None)
                        .await
                    {
                        Ok(verdict) => (verdict, false),
                        // The method can't tell, such as while its node syncs: this attempt
                        // alone waits, as one the journal holds does at a resume.
                        Err(error) => {
                            unless_stop(error)?;
                            (Verdict::NoWord, true)
                        }
                    };
                    // Whether a later answer of the method can finish the attempt: its
                    // history's, where that vouches for it, or its own to the handoff, while
                    // the call still runs or has answered since.
                    let ask_later = (unanswered || matches!(verdict, Verdict::Running))
                        && (history_vouches(&declaration, restored)
                            || matches!(self.own_answer(id, me), (true, _) | (_, Some(_))));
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
                                let outcome = self.report(&mut entry, Initiator::Automatic).await?;
                                self.record_payment_outcome(&outcome).await?;
                                resolved_here = true;
                                continue;
                            }
                        }
                        verdict @ (Verdict::NotMade | Verdict::Refused(_)) if open => {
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
                                // resume, and stays doubtful here.
                                if let Verdict::Refused(_) = verdict {
                                    self.learn_refused(&mut entry).await?;
                                } else {
                                    self.learn_failed(&mut entry, true).await?;
                                }
                                match self.report(&mut entry, Initiator::Automatic).await {
                                    Ok(outcome) => {
                                        self.record_payment_outcome(&outcome).await?;
                                        resolved_here = true;
                                        continue;
                                    }
                                    Err(error) => unless_stop(error)?,
                                }
                            }
                        }
                        // Any other stays doubtful; the verdict kept the doubt beside the
                        // attempt for every later pass. Where a later answer can finish it, its
                        // entry is rebuilt, so each later resume asks about it, as about one
                        // whose entry the backup holds. Without one, only a later reconcile
                        // asks. An entry the journal holds, finished, stays.
                        Verdict::Running | Verdict::NoWord
                            if ask_later
                                && open
                                && !entry_restored.contains_key(&attempt.attempt_id) =>
                        {
                            if let RebuiltEntry::Entry(entry) =
                                self.rebuilt_entry(&obligation, id, restored).await?
                            {
                                self.save(&entry).await?;
                            }
                        }
                        Verdict::NotMade
                        | Verdict::Refused(_)
                        | Verdict::Running
                        | Verdict::Doubt
                        | Verdict::NoWord => {}
                    }
                }
                if open {
                    doubtful.push(id);
                }
            }
            // An outcome written here may have settled the claim: it is read again for the
            // doubt a provider loss leaves.
            if resolved_here {
                read = self.read_claim(&obligation.claim_key).await?;
            }
            let settled = read
                .as_ref()
                .is_some_and(|read| read.view.status == ClaimStatus::Settled);
            claims_read.insert(obligation.claim_key, read.as_ref().map(ClaimSeen::of));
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
        // A payment a restore left in doubt may have been made whether or not its claim lists
        // it, as one whose batch never reached the Dispatch: it is reported by the journal's
        // rule, as its row shows it, unless its obligation is settled (Paykit spec 7.2, 8.4).
        let in_doubt = journal.iter().filter(|e| e.left_in_doubt_by_restore());
        for entry in in_doubt.filter(|_| payer_pass) {
            let attempt = entry.attempt()?;
            let judged = match claims_read.get(&entry.obligation) {
                Some(Some(claim)) => claim.settled || claim.attempts.contains(&attempt.to_bytes()),
                _ => self
                    .local_get::<crate::state::SettledObligation>(&key::settled_obligation(
                        &entry.obligation,
                    ))
                    .await?
                    .is_some(),
            };
            if judged {
                continue;
            }
            let mut rows = report.doubtful.iter_mut();
            if let Some(row) = rows.find(|row| row.obligation == entry.obligation) {
                row.attempts.push(attempt);
                continue;
            }
            report.doubtful.push(Doubtful {
                obligation: entry.obligation,
                attempts: vec![attempt],
                payee: Some(entry.payee),
                request_hash: entry.request_hash()?,
                before_loss: None,
            });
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
        self.retire_doubts(loose, claims_read, &claims, payer_pass)
            .await?;
        // Every own attempt on the payer's obligations was read: new attempts may follow
        // once reconcile mode ends.
        if payer_pass && !finishing {
            self.payer_pass_ran().await?;
        }
        report.resolved = self.payment_outcomes().await?;
        Ok(report)
    }

    /// The claims of `obligations`, read together (Dispatch spec 12.4 step 2): a finished one
    /// costs a share of a page of the list, not a request. A read that fails ends the pass, as
    /// a failed read of one claim does. A claim the map lacks wasn't reached in the call's time,
    /// which doesn't mean that nobody wrote it.
    async fn claims_of(
        &mut self,
        obligations: &[Obligation],
    ) -> Result<BTreeMap<[u8; 32], ClaimLookup>> {
        #[cfg(feature = "test-support")]
        if self.claims_read_singly {
            return Ok(BTreeMap::new());
        }
        if obligations.is_empty() {
            return Ok(BTreeMap::new());
        }
        let keys: Vec<_> = obligations.iter().map(|o| o.claim_key).collect();
        self.read_claims(&keys).await
    }

    /// The claim `claim_key`, as a read of it now shows it, taken from `claims` where they hold
    /// it finished or not there, or where nothing was asked or written since
    /// (`asked_or_written`): the rule and its reasons are at the loop of
    /// [`Paykit::reconcile`]. Any other claim is read here, one `claims` lack included.
    async fn claim_in(
        &mut self,
        claims: &BTreeMap<[u8; 32], ClaimLookup>,
        claim_key: &[u8; 32],
        asked_or_written: bool,
    ) -> Result<Option<ClaimRead>> {
        match claims.get(claim_key) {
            Some(ClaimLookup::Found { read, .. }) if read.view.tombstone || !asked_or_written => {
                Ok(Some(read.clone()))
            }
            Some(ClaimLookup::Absent | ClaimLookup::DeletedAfterFinish(_)) => Ok(None),
            _ => self.read_claim(claim_key).await,
        }
    }

    /// Retire each doubt a running payment left that no reader can consult any more
    /// ([`crate::journal::AttemptFacts::running_seen`]), for an attempt no journal entry
    /// holds (`loose`, read with the journal): its claim is settled, by this app's settled
    /// mark or a claim read, or no longer lists the attempt, or is gone. A doubt raised later
    /// in the same pass is on an attempt the claim shows open or `unknown`, which no end
    /// retires yet. `read` holds the claims this pass judged; any other claim a doubt names is
    /// taken from `claims` or read here ([`Paykit::claim_in`]), where the app may read claims
    /// (`may_read`).
    /// Nothing else ends a doubt: not age, and not the attempt showing `failed` on a claim
    /// not settled, which the check before a new payment still judges with it (Paykit spec
    /// 7.2; Dispatch spec 6.3). An attempt a journal entry holds keeps its doubt with the
    /// entry, and the entry's prune leaves it here.
    pub(crate) async fn retire_doubts(
        &mut self,
        loose: Vec<crate::journal::AttemptFacts>,
        mut read: HashMap<[u8; 32], Option<ClaimSeen>>,
        claims: &BTreeMap<[u8; 32], ClaimLookup>,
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
                        let shown = self.claim_in(claims, &claim, true).await?;
                        let seen = shown.as_ref().map(ClaimSeen::of);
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
        // The record says which Allowance the request goes under, never that this attempt
        // did: the user can pay any of its Billing Periods by hand (Paykit spec 8.3).
        let (payee, claim) = (&obligation.payee, &obligation.claim_key);
        let allowance = match &obligation.record.allowance_id {
            Some(id) if !on_heap(|| self.restored_by_hand(claim, attempt)).await? => {
                let under =
                    on_heap(|| self.restored_payment_allowance(payee, id, claim, attempt)).await?;
                let Some(under) = under else {
                    return Ok(RebuiltEntry::Unrebuildable);
                };
                Some(under)
            }
            _ => None,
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
            record_not_here: false,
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
    /// - a Billing Period's record that holds no message takes no `status` (Paykit wire 5.3):
    ///   it stays as it is, and `done` is conditioned on that. Until the proof reaches the
    ///   record, only the settled claim shows the period paid. `done` goes only for a period
    ///   of the signed request this app holds;
    /// - a record this app can't find or rebuild holds too ([`Refusal::RecordHeld`]).
    ///
    /// A Billing Period's `done` is also conditioned on its request record, which the payer's
    /// own cancellation writes while the attempt is open (Paykit spec 8.2, "Ending"). When a
    /// record changed meanwhile, both records are read and it is tried again, 3 times in all,
    /// as long as the claim is at the step the first try read.
    ///
    /// `unknown` and `failed` move no money toward the payee and need no record update. Neither
    /// is taken for an own attempt whose payment the method reported made, and `failed` is
    /// taken for no attempt this installation saw paid, whichever app made it.
    ///
    /// # Errors
    ///
    /// [`Refusal::NotFound`] for a claim without the attempt, unless it is this app's own
    /// handoff still open, which no claim shows, as for a payment made offline or after a
    /// provider loss: the user's `done` or `failed` then finishes its journal entry, `done`
    /// with the record's update, and writes no claim entry (Paykit spec 7.2, 8.4), while
    /// `unknown` is refused. An offline payment not recorded yet gets no record from `done`
    /// either: a proof the method shows later is still recorded and sent;
    /// [`Refusal::NotNow`] for one whose claim was lost with its provider, until the loss's
    /// window is over ([`crate::LossBoundary::uncertain_until_ms`]), since another own app may
    /// still bring that claim: receive, then call again after it; [`Refusal::NotNow`] too for its
    /// `done`, which writes the record with no claim entry, while another app's attempt on the
    /// claim is open: call again once that one ended. An open attempt of this
    /// installation's own doesn't refuse it, since the `done` is what keeps that one from being
    /// handed off, or handed off again, while it stops nothing in another app;
    /// [`Refusal::Usage`] for `done` on an own attempt this app knows no payment started for,
    /// such as one that still waits before its handoff, also once it was resolved `unknown`:
    /// it goes on or ends `failed` (Paykit spec 7.2); [`Refusal::AlreadyPaid`] for
    /// `failed` or `unknown` on an own attempt the method reported paid, and for `failed` on
    /// any attempt this installation saw paid; [`Refusal::RecordHeld`] for a
    /// `done` whose record can't be updated, with nothing written; [`PaykitError::Conflict`]
    /// when the claim changed between two tries of a `done`, with nothing written; the
    /// Dispatch's refusal, such as `409 conflict`, for a resolution its rows don't allow now, or
    /// for a `done` with no claim entry when the claim changed since it was read.
    pub async fn resolve_attempt(
        &mut self,
        obligation: &[u8; 32],
        attempt: AttemptId,
        resolution: Resolution,
        _confirmed: UserConfirmed,
    ) -> Result<()> {
        // A delivery operation for the whole call (Paykit spec 8.1).
        let _delivery = self.delivery_operation();
        let mut tries = 0;
        let mut step = None;
        loop {
            tries += 1;
            // The call's future goes on the heap, as `receive`'s does: it nests deep.
            let resolved = on_heap(|| {
                self.resolve_attempt_inner(obligation, attempt, resolution, &mut step, _confirmed)
            })
            .await;
            match resolved {
                // The user's word is on the attempt as shown: over a claim that changed since,
                // it isn't tried again. A conflict on a record says nothing of the claim, which
                // the next try compares.
                Err(PaykitError::Client(error))
                    if resolution == Resolution::Done
                        && tries < DONE_TRIES
                        && error.code() == Some(ErrorCode::Conflict)
                        && claim_conflict(error.unkept()).is_none() =>
                {
                    if !on_heap(|| self.period_records_read_again(obligation, &attempt)).await? {
                        return Err(PaykitError::Client(error));
                    }
                }
                resolved => return resolved,
            }
        }
    }

    /// Read again the two records the user's `done` of `attempt` on a Billing Period's
    /// `obligation` is conditioned on: its period record and its request record
    /// ([`Paykit::done_record`]). Returns false for any other obligation without a
    /// Dispatch read, so the caller can return the original conflict.
    async fn period_records_read_again(
        &mut self,
        obligation: &[u8; 32],
        attempt: &AttemptId,
    ) -> Result<bool> {
        let entry = self.journal_entry_on(attempt, obligation).await?;
        // A `done` that goes without its record is conditioned on none.
        let Some(target) = self
            .held_done_target(obligation, attempt, entry.as_ref())
            .await?
        else {
            return Ok(false);
        };
        let held = self.app.shared_record(&self.activity_key(&target)?).await?;
        if self
            .payment_record_moved(entry.as_ref(), &target, held.as_ref())
            .await?
        {
            return Ok(false);
        }
        let Some(record) = self.read_activity(&target, held.as_ref()) else {
            return Ok(false);
        };
        let RecordBinding::Period { request_hash, .. } = record.binding()? else {
            return Ok(false);
        };
        let parent = ActivityTarget::payer(natural_key::request_record(
            &record.counterparty,
            &request_hash,
        ));
        for target in [&target, &parent] {
            self.app.read_record(&target.record_target()).await?;
        }
        Ok(true)
    }

    /// One try of [`Paykit::resolve_attempt`]. `first_step` is the claim's step as the first
    /// try read it, set by that one: `Some(None)` when there was no claim. A later try that
    /// reads another ends in a conflict before it does anything else.
    async fn resolve_attempt_inner(
        &mut self,
        obligation: &[u8; 32],
        attempt: AttemptId,
        resolution: Resolution,
        first_step: &mut Option<Option<u64>>,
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
        let read = self.read_claim(obligation).await?;
        let step = read.as_ref().map(|read| read.view.step);
        if *first_step.get_or_insert(step) != step {
            return Err(PaykitError::Conflict("the claim changed meanwhile".into()));
        }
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
            // No claim shows the attempt, as for a payment made offline, after a provider loss
            // or once the claim is gone past its window: an own handoff still open stays
            // "potentially paid", and only a receipt or the user can resolve it (Paykit spec
            // 7.2, 8.4). The user's `done` or `failed` finishes its journal entry, `done` with
            // the record's update, and writes no claim entry, there being none to write on. A
            // payment the method reported made waits for a resume, which records it with its
            // proof, unless a restore left it in doubt.
            None if resolution != Resolution::Unknown
                && entry.as_ref().is_some_and(|e| {
                    e.may_have_handed_off() || e.restored && e.stage == Stage::RailPaid
                }) =>
            {
                // The backup of a restored one may be older than its claim's end.
                if let Some(own) = entry.as_ref().filter(|e| !e.restored) {
                    self.refuse_while_claim_may_come(own).await?;
                }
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
            // A payment this app knows never started can't have been made: its attempt ends in
            // a handoff or `failed` (Paykit spec 7.2 step 1, "Waiting before the handoff"). The
            // user's `done` on it would show the payment made and count it under its Allowance
            // (Paykit spec 8.3), with no money moved.
            if basis == Basis::Owner && entry.as_ref().is_some_and(JournalEntry::never_started) {
                return Err(Refusal::Usage(
                    "Paykit spec 7.2: no payment started for this attempt, so it can't be \
                     resolved as paid"
                        .into(),
                )
                .into());
            }
            // An own payment the method reported paid: its outcome, with the proof.
            if let Some(mut paid) = entry
                .clone()
                .filter(|e| basis == Basis::Owner && e.stage == Stage::RailPaid)
            {
                return match on_heap(|| self.write_outcome(&mut paid, true, false, None)).await? {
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
            // With no claim entry, the record would say paid while another app's open attempt can
            // still pay, as nothing of this `done` stops it: it waits for that one's end. One this
            // installation holds is kept from being handed off by the `done` (`paid_beside`).
            if op.is_none() {
                let attempts = read.iter().flat_map(|read| &read.view.attempts);
                for open in attempts.filter(|a| a.outcome == Outcome::Open) {
                    let id = AttemptId::from_bytes(open.attempt_id);
                    if self.journal_entry_on(&id, obligation).await?.is_none() {
                        let reason = crate::NotNowReason::ReadAgain(ANOTHER_APP_IS_PAYING);
                        return Err(Refusal::NotNow(reason).into());
                    }
                }
            }
        }
        // The user's `done` on a payment this app may have handed off
        // ([`JournalEntry::may_have_handed_off`]) says it was made: the user's word stands
        // where the method's history would, so an acceptance the entry still owes goes
        // first, and the record places it (Paykit spec 7.2 step 2). One that can't be queued
        // now refuses the call with nothing written; the user tries again. The entry can't
        // wait in `AcceptanceOwed`: that stage holds a proof. One the method reported failed
        // sends none.
        // The record `done` goes with is found first, and a value there only waiting for its
        // scope key refuses the call before anything is released: the acceptance goes only
        // with a `done` that can be written now.
        // An offline payment not recorded yet takes the user's word in the journal alone: it is
        // recorded once the method shows it made, with the proof the payee is sent, and only
        // where no record of it is (Paykit spec 8.4, Late recording).
        let recorded_later = op.is_none()
            && entry
                .as_ref()
                .is_some_and(JournalEntry::awaits_first_recording);
        let done_target = match resolution {
            Resolution::Done if !recorded_later => {
                self.done_target(obligation, &attempt, entry.as_ref())
                    .await?
            }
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
        let record_update = match &done_target {
            Some(target) => Some(on_heap(|| self.done_record(target, entry.as_ref())).await?),
            None => None,
        };
        let on_claim = op.is_some();
        let mut batch = OpBatch::for_protocol(crate::protocol::BACKUP_NAME);
        if let Some(op) = op {
            batch = batch
                .op(op.kind())
                .obligation_deadline(*obligation, deadline);
        }
        match record_update {
            Some((conditions, Some(write))) => batch = batch.entry((conditions, write)),
            Some((conditions, None)) => batch = conditions.into_iter().fold(batch, OpBatch::when),
            None => {}
        }
        // With no claim entry, the record's update goes only while the claim is as just read:
        // an attempt another app opens on it meanwhile refuses the `done`, as one open then.
        let paid_off_claim = !on_claim && resolution == Resolution::Done;
        if paid_off_claim {
            batch = batch.when(Condition::ClaimStep {
                claim_key: *obligation,
                step: step.unwrap_or(0),
            });
        }
        // An Allowance ledger's outcome goes only beside the claim entry it records: a
        // ledger successor with no claim entry in its batch can't be verified again (Paykit
        // spec 8.3), as at a payment's outcome. With no claim, the reservation stays counted.
        if let Some(own) = entry
            .as_ref()
            .filter(|_| on_claim && basis == Basis::Owner && resolution != Resolution::Unknown)
        {
            // One try only: the Allowance and its ledger are read, not taken as held.
            let done = resolution == Resolution::Done;
            batch = on_heap(|| self.executor_outcome(own, done, false, batch)).await?;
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
                entry.finish(paid_off_claim);
                let outcome_write = self.user_resolved_outcome_write(attempt, resolved).await?;
                let mut tx = crate::state::Tx::default();
                if ask {
                    let held = self
                        .attempt_facts(&attempt)
                        .await?
                        .unwrap_or_else(|| crate::journal::AttemptFacts::of(&attempt));
                    let mut next = held.clone();
                    if next.proof.is_none() && !next.method_failed {
                        next.ask_again = true;
                    }
                    next.check()?;
                    if !held.grows_to(&next) {
                        return Err(PaykitError::corrupt());
                    }
                    *entry = entry.clone().with_facts(Some(&next))?;
                    entry.check_bound(|input| self.app.blind(input))?;
                    tx.journal(entry)?
                        .put(&key::attempt_facts(&attempt), &next)?;
                } else {
                    entry.end_before_the_call();
                    entry.enter_stage(Stage::Finished);
                    tx.extend(self.journal_write(entry)?);
                }
                if let Some(write) = outcome_write {
                    tx.extend(vec![write]);
                }
                self.local_commit(tx).await?;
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
            let never_started = entry.never_started();
            self.end_wait_unfunded(entry).await?;
            // Known never to have started, it keeps that as it ends, also where the user
            // resolved it `unknown`: a `done` on it later is refused all the same.
            entry.failed_before_call |= never_started;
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
            entry.finish(paid_off_claim);
            batch = batch.locals(self.journal_write(entry)?);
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
            let _ = self.keep_settled_mark(obligation, None).await;
        }
        Ok(())
    }

    /// The payer's activity record a user's `done` without a proof updates, found in what this
    /// app holds: from the journal entry, the attempt of a payment without a request, or the
    /// request records. Nothing is read at the Dispatch. `None` when none names the obligation
    /// and records of the payer's side were moved, or may have been.
    ///
    /// # Errors
    ///
    /// [`Refusal::RecordHeld`] when no record can be found.
    async fn held_done_target(
        &self,
        obligation: &[u8; 32],
        attempt: &AttemptId,
        entry: Option<&JournalEntry>,
    ) -> Result<Option<ActivityTarget>> {
        let own = self.identity();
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
            if self.payer_records_moved().await? {
                return Ok(None);
            }
            return Err(Refusal::RecordHeld("no payer record names the obligation".into()).into());
        };
        Ok(Some(ActivityTarget::payer(natural)))
    }

    /// The record of [`Paykit::held_done_target`], ready for the write of a user's `done`
    /// without a proof ([`Paykit::done_record`]): after a provider loss it is read again first.
    /// `None` for one that was moved, or may have been ([`Paykit::payment_record_moved`]): the
    /// `done` then goes without it, as a payment's outcome does (Paykit spec 6.1, "A late
    /// message or payment").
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
    ) -> Result<Option<ActivityTarget>> {
        let Some(target) = self.held_done_target(obligation, attempt, entry).await? else {
            return Ok(None);
        };
        let key = self.activity_key(&target)?;
        // A write of `paid` would end a divergence only this read shows (Paykit spec 6).
        if self.lost_a_provider() {
            on_heap(|| self.read_before_write(&target)).await?;
        }
        let held = self.activity_write_base(&key).await?;
        if self
            .payment_record_moved(entry, &target, held.as_ref())
            .await?
        {
            return Ok(None);
        }
        if held.is_some_and(|r| crate::hold::awaits_key(&r.content)) {
            return Err(crate::hold::value_awaits_key());
        }
        // A user's `done` by hand on a record paused after a view showed it divergent waits
        // for the user's confirmation of that record first (Paykit spec 6).
        Box::pin(self.refuse_while_paused(&[key])).await?;
        Ok(Some(target))
    }

    /// The payer's activity record's update for a user's `done` without a proof (Paykit spec
    /// 7.2 step 3, as [`Paykit::resolve_attempt`] says) at `target` ([`Paykit::done_target`]):
    /// with the journaled acceptance placed and `status` `paid`, built on the version held, so
    /// `done` and the update are applied together or not at all. An absent record that wasn't
    /// moved is rebuilt from `entry`; one that doesn't read, with no copy this app trusts, or one
    /// that can't be rebuilt, holds. A Billing Period's record that holds no message takes no
    /// `status` (Paykit wire 5.3): no write then, only the condition that it stays as held. A
    /// period needs its signed request, which has to name it.
    async fn done_record(
        &mut self,
        target: &ActivityTarget,
        entry: Option<&JournalEntry>,
    ) -> Result<(Vec<Condition>, Option<OpKind>)> {
        let held =
            |why: &str| -> crate::error::PaykitError { Refusal::RecordHeld(why.into()).into() };
        let key = self.activity_key(target)?;
        let current = self.activity_write_base(&key).await?;
        let read = match current.as_ref() {
            None => None,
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
            if self.lost_a_provider() {
                on_heap(|| self.read_before_write(&parent)).await?;
            }
            Box::pin(self.refuse_while_paused(&[parent_key])).await?;
            let base = self.activity_write_base(&parent_key).await?;
            let request = self.read_activity(&parent, base.as_ref());
            if !request.as_ref().is_some_and(|request| {
                crate::periods::request_for_payment(request, &record, &binding).is_some()
            }) {
                return Err(held(
                    "the Billing Period isn't one of a signed request this app holds",
                ));
            }
            conditions.push(self.app.record_condition(&parent_key).await?);
            if record.stored().is_empty() {
                conditions.push(self.app.record_condition(&key).await?);
                return Ok((conditions, None));
            }
        }
        record.status = Some("paid".into());
        let value = record.to_json()?;
        let (conditions, write) = self
            .app
            .record_op(&target.record_target(), Some(&value), conditions)
            .await?;
        Ok((conditions, Some(write)))
    }

    /// Paykit's own steps before its part of reconcile mode ends (Dispatch spec 12.4 step
    /// 2.4), over the records already listed, ending nothing. A restore whose verdict Paykit
    /// hasn't taken counts as not clean; the re-send requests to open requests' counterparties
    /// are queued, once, if [`Paykit::reconcile`] didn't queue them (Paykit spec 7.2); and the
    /// left-out marks no entry stands behind go. Each step is safe to run again. Paykit's own
    /// restore-held messages aren't among them: a later [`Paykit::receive`] decides those
    /// (Paykit spec 7.2).
    ///
    /// # Errors
    ///
    /// Nothing ends while the asks can't be queued.
    async fn before_reconcile_ends(&mut self) -> Result<()> {
        on_heap(|| self.restore_verdict_not_known_holds()).await?;
        let asks_owed = self
            .local_get::<RestoreHold>(key::RESTORE_HOLD)
            .await?
            .is_some_and(|hold| hold.asks_due());
        if asks_owed {
            // Only queued: the next receive sends them.
            on_heap(|| self.queue_restore_asks()).await?;
        }
        on_heap(|| self.drop_unbacked_left_out()).await
    }

    /// Refuse a removed app ([`Paykit::refuse_removed`]) on the local state reloaded first, as
    /// a failed commit may have left it stale. Every end of reconcile mode runs it before it
    /// answers or ends anything: before the reload, which a failing store ends, and after it,
    /// which can show the removal.
    async fn refuse_removed_after_reload(&mut self) -> Result<()> {
        self.refuse_removed()?;
        self.app.pending_duty_events().await?;
        self.refuse_removed()
    }

    /// Finish Paykit's reconciliation by itself (Paykit spec 7.3; Dispatch spec 8.3, 12.4
    /// step 2.4). It reconciles as [`Paykit::reconcile`] does, but over what the receives
    /// read: it never reads the feed or lists the records itself. Then it ends Paykit's part
    /// of reconcile mode with no confirmation once nothing holds it.
    ///
    /// A host calls it after each [`Paykit::receive`], always, also once it has answered
    /// `Done`, and so keeps no state of its own about a restore. A payment record sealed under
    /// a scope key the app doesn't hold can open at any later receive: a payment made after
    /// the backup that only that record names is reported, and its proof sent, by the call
    /// after it, not by the receive or a resume. With nothing due a call sends no request and
    /// writes nothing: it reads the events not acknowledged yet, two marks, and each record
    /// that still waits for its key, from the store. It answers:
    ///
    /// - [`ReconcileFinish::Done`]: Paykit's part is over, or there was nothing to finish
    ///   (outside reconcile mode, with no payer pass owed, it sends nothing). It carries the
    ///   report of the reconciliation it ran. Payments in doubt don't hold the end: from it
    ///   on, uncertainty is per obligation (Dispatch spec 12.4 step 2.4), each one held as
    ///   before until the user decides it ([`Paykit::resolve_attempt`]). A one-time
    ///   request's row shows it ([`crate::RequestStatus::MayBePaid`]), a Billing Period's
    ///   view too ([`crate::PeriodView::may_be_paid`]), and [`Paykit::reconcile`] lists the
    ///   ones in doubt again whenever the host asks. Nor does a record sealed under a scope
    ///   key the app doesn't hold, which may never come (Dispatch spec 3.5): a payment on
    ///   that record's own obligation stays refused ([`crate::NotNowReason::ValueAwaitsKey`]),
    ///   and every other payment reads its own claim first. The first call after the key
    ///   came reconciles again, for a payment made after the backup that the record hid.
    ///   Payments resume once every protocol the app runs has finished.
    /// - [`ReconcileFinish::Later`]: only this app's own next receives are missing: the
    ///   restore's first read, a read to the end of the feed, the records still listing, a
    ///   provider loss's evidence upload, or a raise of the block floor to send again. Nothing
    ///   ended. A call that finds a read owed at its start sends and changes nothing; one that
    ///   finds the wait later has reconciled already, which is safe to run again. Call again
    ///   after the next receive and show nothing.
    ///
    /// It asks the user nothing, also when the app can't verify its history, as after more
    /// than 30 days away: the end of the mode ends that too (Dispatch spec 8.3). The answer
    /// comes from state only: a call that answers `Later` leaves the next call the same answer
    /// until the state changes. It never ends another protocol's part, and it decides,
    /// acknowledges or clears nothing of a payment in doubt. A restore whose first read gave
    /// no verdict counts as not clean at the end. It writes what
    /// [`Paykit::reconcile`] writes, but the payer pass's mark, which holds new payments
    /// after a restore, stays until this call answers `Done`. `payer_skipped` asks nothing:
    /// it is set only for an app without `paykit_pay`.
    ///
    /// # Errors
    ///
    /// Transport, store, Dispatch and rail failures, alarms and
    /// [`crate::Refusal::HeldForUser`], as [`Paykit::reconcile`] returns them; never as
    /// `Later`. While the wallet is stopped, the client's own refusal, as from any other
    /// call, since no read ends the wait: [`ClientRefusal::Stopped`],
    /// [`ClientRefusal::Left`], [`ClientRefusal::Gone`] for an app the Dispatch no longer
    /// takes or whose account is gone, [`ClientRefusal::RecoveryRequired`]; and
    /// [`crate::Refusal::AppRemoved`] for one its signer removed.
    ///
    /// An error ends nothing, except a store failure right after the end: the payer pass's mark
    /// stays then, and the next call runs the pass again and answers `Done`. The reconciliation
    /// and Paykit's own steps before the end may have run by the time of an error: a restore
    /// with no verdict counts as not clean, and its re-send requests are queued, once. They
    /// come before the end since a stop after an end without them would lose the re-send
    /// requests, and each is safe to run again.
    ///
    /// [`crate::Refusal::NotNow`], or the client's [`ClientRefusal::NotNow`], where the next
    /// reads may not end the wait: once several reads in a row stopped short of the feed, as
    /// while `identity.json` lists a renewed certificate the app refused
    /// ([`crate::NotNowReason::RecordsNotListed`], [`crate::NotNowReason::ReadAgain`]), while
    /// the current scope key isn't stored yet ([`crate::NotNowReason::ScopeKeysAwaited`]), and
    /// for any other refusal of the reconciliation that no read the app owes explains. Nothing
    /// ended, payments stay refused, and there is nothing to ask the user: call again after a
    /// later receive. It answers by itself once what is missing is there.
    pub async fn finish_reconcile(&mut self) -> Result<ReconcileFinish> {
        // A delivery operation for the whole call (Paykit spec 8.1).
        let _delivery = self.delivery_operation();
        on_heap(|| self.finish_reconcile_inner()).await
    }

    async fn finish_reconcile_inner(&mut self) -> Result<ReconcileFinish> {
        self.refuse_removed_after_reload().await?;
        self.refuse_while_stopped().await?;
        // Without `paykit_pay` no pass runs, so none is owed.
        let pass_owed = self.holds("paykit_pay")
            && (self.payer_pass_owed().await? || self.payer_pass_due_again().await?);
        if !self.app.reconcile_mode() && !pass_owed {
            // An end whose store failure left unknown that it applied is found over here.
            self.sync_continuity();
            return Ok(ReconcileFinish::Done(None));
        }
        self.refresh_own()?;
        if self.reads_or_listing_owed().await? {
            self.refuse_while_reads_fall_short().await?;
            return Ok(ReconcileFinish::Later);
        }
        let report = match self.reconcile_inner(true).await {
            Ok(report) => report,
            Err(error) => return self.later_or(error).await,
        };
        if self.reads_owed().await? {
            return Ok(ReconcileFinish::Later);
        }
        // A raise of the block floor kept unanswered, which the next receive sends again.
        if self.floor_write_is_kept().await? {
            return Ok(ReconcileFinish::Later);
        }
        if let Err(error) = on_heap(|| self.before_reconcile_ends()).await {
            return self.later_or(error).await;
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
            Err(error) => end_refused(error),
        }
    }

    /// Refused for now once [`READS_SHORT_OF_FEED`] reads in a row stopped short of the feed,
    /// so that a wait the next reads may never end isn't answered as [`ReconcileFinish::Later`].
    /// The client lists the shared records before the feed. While `identity.json` lists a
    /// renewed certificate the app refused, no read completes that listing (Dispatch spec
    /// 4.2, 12.4). Nor does one while a scope key is missing, until the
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
        match [refused, self.held_stop()]
            .into_iter()
            .flatten()
            .find(stops_resume)
        {
            Some(stop) => Err(stop),
            None => Ok(()),
        }
    }

    /// Whether one of this app's own next reads holds any protocol's end of reconcile mode
    /// now: a provider loss's evidence upload (Dispatch spec 12.6 step 3), the restore's first
    /// read, or a read to the end of the feed in this load, or since a provider loss was
    /// followed (Dispatch spec 8.3, 12.4 step 2.4). A payment in doubt, an open one, and a
    /// record sealed under a key the app doesn't hold hold nothing: each stays with its own
    /// obligation.
    async fn reads_owed(&self) -> Result<bool> {
        use pubky_dispatch_client::app::RecoveryStep;
        if !self.app.reconcile_mode() {
            return Ok(false);
        }
        let upload_owed = self
            .app
            .recovery_info()
            .await?
            .is_some_and(|info| info.step <= RecoveryStep::Upload);
        Ok(upload_owed || self.first_read_pending() || !self.feed_reads().at_end)
    }

    /// Whether a read of this app's own still has to come before Paykit's end: one that holds
    /// any protocol's ([`Paykit::reads_owed`]), or the listing of the shared records.
    async fn reads_or_listing_owed(&self) -> Result<bool> {
        Ok(self.reads_owed().await?
            || self.app.listing_owed().await?
            || self.unlisted().await?.is_some())
    }

    /// The answer to `error`, met before the end: [`ReconcileFinish::Later`] for a refusal for
    /// now, Paykit's own or the client's, while a read of this app's own is owed, which
    /// explains it. Every other failure stays an error, and so does a refusal for now that no
    /// owed read explains, such as one for a scope key the signer hasn't stored: more reads
    /// alone may never end it, and `Later` would hide it.
    async fn later_or(&self, error: PaykitError) -> Result<ReconcileFinish> {
        let for_now = matches!(
            &error,
            PaykitError::Refused(Refusal::NotNow(_))
                | PaykitError::Client(AppError::Refused(ClientRefusal::NotNow(_)))
        );
        if for_now && self.reads_or_listing_owed().await? {
            Ok(ReconcileFinish::Later)
        } else {
            Err(error)
        }
    }

    /// For a host that finishes another protocol's part of reconcile mode by itself (as
    /// `swap`'s, Dispatch spec 12.4 step 2.4): whether this app's own next reads hold its end,
    /// judged as [`Paykit::finish_reconcile`] judges Paykit's. Call it once the protocol's
    /// records were read. While it is held, call again after the next receive; once it isn't,
    /// end with [`Paykit::end_protocol_reconcile`], and release what the restore held of the
    /// protocol's only once that answers `Done`. It sends and changes nothing. Beside the
    /// causes every protocol shares, a listing owed holds the end. A record of the protocol's
    /// sealed under a key the app doesn't hold may never open, so it doesn't hold the end, and
    /// shows the host nothing; nor does a certificate without `scope` hold it.
    ///
    /// # Errors
    ///
    /// As [`Paykit::finish_reconcile`], and [`crate::NotNowReason::ScopeKeysAwaited`] while
    /// the app lacks the current key of `scope`.
    pub async fn protocol_reconcile_held(&mut self, scope: &str) -> Result<bool> {
        self.refuse_removed_after_reload().await?;
        self.refuse_while_stopped().await?;
        if !self.app.reconcile_mode() {
            return Ok(false);
        }
        let epoch = self.app.data_epoch();
        if self.app.cert().holds_scope(scope) && self.app.scope_key(epoch, scope).is_none() {
            return Err(crate::hold::keys_awaited());
        }
        if self.reads_owed().await? || self.app.listing_owed().await? {
            self.refuse_while_reads_fall_short().await?;
            return Ok(true);
        }
        Ok(false)
    }

    /// End `protocol`'s part of reconcile mode with no confirmation, once
    /// [`Paykit::protocol_reconcile_held`] answered `false` (Dispatch spec 12.4 step 2.4). A
    /// refusal is answered as [`Paykit::finish_reconcile`] answers one, and nothing ended.
    /// Outside reconcile mode, or with the protocol's part already ended, it answers `Done`
    /// again, so a host stopped after it calls once more to run what follows the end.
    ///
    /// # Errors
    ///
    /// [`crate::Refusal::AppRemoved`] in a removed app; a store failure, and any client error
    /// other than a refusal for now.
    pub async fn end_protocol_reconcile(&mut self, protocol: &str) -> Result<ReconcileFinish> {
        self.refuse_removed_after_reload().await?;
        match Box::pin(self.app.end_reconcile_for(protocol)).await {
            Ok(_) => {
                self.sync_continuity();
                Ok(ReconcileFinish::Done(None))
            }
            Err(error) => end_refused(error),
        }
    }
}

/// The answer where the client refused the end of a protocol's part itself: its refusal for
/// now is only for the restore's own checks or a provider loss's evidence upload, each of
/// which a later read ends (Dispatch spec 12.4 step 2.4, 12.6 step 3).
fn end_refused(error: AppError) -> Result<ReconcileFinish> {
    match error {
        AppError::Refused(ClientRefusal::NotNow(_)) => Ok(ReconcileFinish::Later),
        error => Err(error.into()),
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
    /// Only this app's own next receives are missing. Nothing ended: call again after the next
    /// one, and show nothing. A wait those may not end is a refusal for now instead
    /// ([`crate::Refusal::NotNow`]).
    Later,
}
