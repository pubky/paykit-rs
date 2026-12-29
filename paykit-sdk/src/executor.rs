//! Same-executor accounting after a device restore (Paykit spec 8.3).

mod after_loss;
mod approval;
mod believed;
mod checkpoint;
mod compaction;
mod evidence;
mod grant;
mod ledger;
#[cfg(feature = "test-support")]
pub use ledger::with_early_ledger_compaction;
#[cfg(feature = "test-support")]
pub use resume::with_pause_before_last_resume_read;
mod outcomes;
mod preparation;
pub(crate) use evidence::OwnWrite;
pub(crate) use preparation::LedgerProposal;
mod restore;
mod resume;
pub use resume::{
    AllowanceResume, AllowanceResumeOffer, AllowanceResumeToken, ResumeOutcome, ResumeUnavailable,
};
mod spend;
pub(crate) use checkpoint::ExecutorHistory;
pub(crate) use compaction::LedgerCompaction;
pub(crate) use spend::{standing, AllowanceReservation, JournalAllowance, Standing};

use std::collections::{HashMap, HashSet};

use paykit_lib::allowances::{usage, AllowanceTerms, AttemptEvidence, ClaimState, Ledger, Usage};
use paykit_lib::AttemptId;

use crate::rail::{AllowanceHandoff, Rail, RailOutcome};

/// This installation can't establish the Allowance's usage on its own: its user confirms a
/// resume where one is offered, or ends it (Paykit spec 8.3).
fn not_resumed() -> crate::Refusal {
    crate::Refusal::HeldForUser(crate::HeldForUserReason::AllowanceNotResumedAfterRestore)
}

/// The proposal must belong to the Allower's surviving history as of the grant.
pub(crate) fn in_grant_history(
    proposed: u64,
    grant_generation: u64,
    recovery_from: Option<u64>,
) -> bool {
    proposed > recovery_from.unwrap_or(0) && proposed <= grant_generation
}

/// Claim state for a verified reservation. A settled tombstone for an already accepted
/// payment also needs the dated payer proof and the independently matched transfer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ReservationClaim {
    obligation: [u8; 32],
    state: ClaimState,
}

/// A complete wallet inventory can still contain an unclassified payment. Its
/// original attempt must be attributed before a missing service entry is an alarm.
struct Accounting {
    counted: Usage,
    unclassified: Vec<AllowanceHandoff>,
    /// The evidence the ledger write takes, from the same verdicts as `counted`.
    writes: HashMap<AttemptId, AttemptEvidence>,
}

/// The payer's complete history: `Some(Some(_))` when the method gives it, `Some(None)` when
/// it gives none, and `None` when reading it failed. A failed read is no answer (Paykit spec
/// 8.3), never a reason to take own lookups instead. A method that declares no history, or
/// one that doesn't survive a restore, gives none without being asked
/// ([`Rail::allowance_history`]).
async fn wallet_history(rail: &dyn Rail, payer: [u8; 32]) -> Option<Option<Vec<AllowanceHandoff>>> {
    if !declares_complete_history(&rail.declaration()) {
        return Some(None);
    }
    rail.allowance_history(payer).await.ok()
}

impl crate::Paykit {
    /// The wallet's complete history ([`wallet_history`]), keeping in memory whether it gave
    /// one, for the view (`complete_history_answer`).
    pub(crate) async fn read_wallet_history(&mut self) -> Option<Option<Vec<AllowanceHandoff>>> {
        let read = wallet_history(&*self.rail, self.identity()).await;
        if let Some(answer) = &read {
            self.complete_history_answer = Some(answer.is_some());
        }
        read
    }
}

/// Whether a method that declares `declaration` gives the payer's complete history across a
/// restore ([`wallet_history`]): it keeps a history, and that history survives the restore.
fn declares_complete_history(declaration: &crate::rail::RailDeclaration) -> bool {
    declaration.history && declaration.history_survives_restore
}

/// A lookup's answer for one attempt, as a resume keeps it: the method's error for a lookup
/// that failed, `Ok(None)` for an attempt the method doesn't know.
pub(crate) type LookupAnswer = Result<Option<RailOutcome>, crate::rail::RailError>;

/// The attempts a ledger is reconciled with.
pub(crate) struct Inventory {
    handoffs: Vec<AllowanceHandoff>,
    /// Those listed pending on no word of the method's: each stays reserved, but a failure
    /// the wallet decided is still copied into the ledger ([`MethodShows::NoWord`]).
    no_word: HashSet<AttemptId>,
}

impl From<Vec<AllowanceHandoff>> for Inventory {
    fn from(handoffs: Vec<AllowanceHandoff>) -> Self {
        Self {
            handoffs,
            no_word: HashSet::new(),
        }
    }
}

/// A complete history's inventory with another installation's later attempts held, as
/// [`Paykit::later_attempts_of_others`] gives them: one the history doesn't show paid counts
/// pending, a `Failed` answer included, so it stays reserved until it is `done`; one it shows
/// paid stays paid (Paykit spec 8.3, Resuming on confirmation).
fn hold_later_attempts(inventory: &mut Inventory, later: Vec<AllowanceHandoff>) {
    for held in later {
        let id = held.attempt_id;
        match inventory.handoffs.iter_mut().find(|l| l.attempt_id == id) {
            Some(listed) if listed.outcome != RailOutcome::Failed => continue,
            Some(listed) => listed.outcome = RailOutcome::Pending,
            None => inventory.handoffs.push(held),
        }
        inventory.no_word.insert(id);
    }
}

/// What an executor's own lookups give ([`crate::Paykit::own_attempts_inventory`]): the
/// handoffs and the obligations held from automatic payment, once every lookup answered;
/// and every paid answer for an attempt this installation never journaled, whatever the rest
/// answered.
type OwnInventory = (
    Option<(Inventory, Vec<[u8; 32]>)>,
    Vec<(AttemptId, [u8; 32])>,
);

/// The method lookups a resume made, by attempt, kept only while that resume runs: each
/// attempt is asked at most once per resume (Paykit spec 7.2). The resume holds a
/// [`ResumeLookupsGuard`], whose drop clears them however the resume ends, a cancelled one
/// included, so no later call takes an answer from it. It also keeps the entries
/// the ledger's own lookups learned paid meanwhile, for the recheck to report in the same
/// resume, and the attempts a check that decides a write asked about afresh, whose answers
/// are kept for no other step: the recheck doesn't ask them again in that resume.
#[derive(Clone, Default)]
pub(crate) struct ResumeLookups(
    std::sync::Arc<std::sync::Mutex<Option<HashMap<AttemptId, LookupAnswer>>>>,
    std::sync::Arc<std::sync::Mutex<std::collections::HashSet<AttemptId>>>,
    std::sync::Arc<std::sync::Mutex<std::collections::HashSet<AttemptId>>>,
);

/// Clears its [`ResumeLookups`] when dropped.
pub(crate) struct ResumeLookupsGuard(ResumeLookups);

impl Drop for ResumeLookupsGuard {
    fn drop(&mut self) {
        *self.0.held() = None;
        self.0.learned().clear();
        self.0.checked().clear();
    }
}

impl ResumeLookups {
    fn held(&self) -> std::sync::MutexGuard<'_, Option<HashMap<AttemptId, LookupAnswer>>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn learned(&self) -> std::sync::MutexGuard<'_, std::collections::HashSet<AttemptId>> {
        self.1
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn checked(&self) -> std::sync::MutexGuard<'_, std::collections::HashSet<AttemptId>> {
        self.2
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Mark `attempt` asked about afresh by a check that decides a write, while a resume runs;
    /// nothing outside one. Its answer is not kept.
    pub(crate) fn check(&self, attempt: AttemptId) {
        if self.active() {
            self.checked().insert(attempt);
        }
    }

    /// Whether a check that decides a write asked about `attempt` in this resume.
    pub(crate) fn checked_in_resume(&self, attempt: &AttemptId) -> bool {
        self.checked().contains(attempt)
    }

    /// Keep lookups from now until the returned guard drops.
    pub(crate) fn start(&self) -> ResumeLookupsGuard {
        *self.held() = Some(HashMap::new());
        self.learned().clear();
        self.checked().clear();
        ResumeLookupsGuard(self.clone())
    }

    /// The answer this resume got for `attempt`, if it asked.
    pub(crate) fn get(&self, attempt: &AttemptId) -> Option<LookupAnswer> {
        self.held()
            .as_ref()
            .and_then(|asked| asked.get(attempt).cloned())
    }

    /// Whether a resume is running.
    pub(crate) fn active(&self) -> bool {
        self.held().is_some()
    }

    /// Mark `attempt` learned paid while a resume runs, for its recheck to report; nothing
    /// outside one.
    pub(crate) fn learn(&self, attempt: AttemptId) {
        if self.active() {
            self.learned().insert(attempt);
        }
    }

    /// Whether this resume learned `attempt` paid.
    pub(crate) fn learned_paid(&self, attempt: &AttemptId) -> bool {
        self.learned().contains(attempt)
    }

    /// Keep `answer` for `attempt` while a resume runs; nothing outside one.
    pub(crate) fn note(&self, attempt: AttemptId, answer: LookupAnswer) {
        if let Some(asked) = self.held().as_mut() {
            asked.insert(attempt, answer);
        }
    }
}

impl crate::Paykit {
    /// The attempts of `ledger` that aren't `done`, open entries and compacted failures, that
    /// another installation of the App ID wrote after a confirmed resume (`spent`, the
    /// attempts every confirmation counted spent for good): neither counted nor held as its
    /// own, unrestored, by this installation's journal. Each is given as a pending handoff,
    /// with its obligation. Every read counts them so (Paykit spec 8.3, Resuming on
    /// confirmation: "An attempt another installation of the same App ID writes later stays
    /// reserved until it is `done`, its obligation not paid automatically meanwhile, and
    /// doesn't make usage unknown"), under its own lookups and under a complete history alike
    /// ([`hold_later_attempts`]).
    pub(super) async fn later_attempts_of_others(
        &self,
        asset: &paykit_lib::Asset,
        ledger: &Ledger,
        spent: &HashSet<AttemptId>,
    ) -> crate::Result<Vec<(AllowanceHandoff, [u8; 32])>> {
        let open = ledger
            .entries
            .iter()
            .filter(|entry| entry.outcome != Some(paykit_lib::allowances::EntryOutcome::Done))
            .map(|entry| {
                (
                    entry.attempt_id,
                    entry.obligation,
                    &entry.asset,
                    &entry.value,
                )
            });
        let compacted = ledger
            .failed
            .iter()
            .map(|item| (item.attempt_id, item.obligation, asset, &item.value));
        let mut later = Vec::new();
        for (attempt_id, obligation, asset, value) in open.chain(compacted) {
            if spent.contains(&attempt_id) {
                continue;
            }
            if !self.made_here(&attempt_id, &obligation).await? {
                later.push((
                    AllowanceHandoff {
                        attempt_id,
                        amount: paykit_lib::PaymentAmount {
                            value: value.clone(),
                            asset: asset.clone(),
                        },
                        outcome: RailOutcome::Pending,
                    },
                    obligation,
                ));
            }
        }
        Ok(later)
    }

    /// Whether this installation's journal holds `attempt`, on the claim `obligation`, as one
    /// it made itself and no restore left in doubt (Paykit spec 8.3, Own lookups outside a
    /// restore).
    async fn made_here(&self, attempt: &AttemptId, obligation: &[u8; 32]) -> crate::Result<bool> {
        Ok(self
            .journal_entry_on(attempt, obligation)
            .await?
            .is_some_and(|entry| !entry.restored))
    }

    /// This executor's own method's answer for each attempt its ledger lists that isn't
    /// `done`, in place of the account-wide history, for an executor that was never restored
    /// and has held every grant of the Allowance (Paykit spec 8.3, Own lookups outside a
    /// restore). Every attempt in such an executor's ledger is one this app made: the initial
    /// ledger is empty, and only its own executor batches add entries; the host answers the
    /// lookup for every installation of the App ID (Paykit spec 11). `None` from a method that
    /// keeps its history for good means an attempt was never handed off ("Not listed") only
    /// where this installation's journal holds it as one it made itself
    /// ([`Self::made_here`]), the reading Paykit spec 7.2 already makes of an own attempt
    /// within the retention. An attempt the journal doesn't hold so may be another
    /// installation's, whose payment this method may not know: `None` releases nothing of it.
    /// It is listed pending, so it stays reserved until it is `done` while usage stays known,
    /// and its obligation is returned with the others held from automatic payment. A method
    /// whose history has a retention gives no answer this way, since an attempt's age can't be
    /// told from the ledger alone: `None`, which holds automatic payment, as an unreadable
    /// history does. A method without history, or a lookup that fails, answers `None` too.
    ///
    /// Each paid answer is kept with its proof as soon as it comes ([`Self::keep_own_paid`]),
    /// before a later lookup can fail, and an attempt a resume already asked about takes the
    /// answer it got, a failed lookup included: at most one lookup per attempt per resume
    /// (Paykit spec 7.2). A paid answer for an attempt this installation's journal doesn't
    /// hold, such as another installation's of the same App ID, is returned beside the
    /// answers, also when a lookup fails, for the caller to keep as seen with the claim's
    /// deadline: a verified payment is never dropped (Paykit spec 7.1, No new attempt once
    /// paid; 7.2, "Failed means definitively not paid").
    ///
    /// A handoff the ledger doesn't list can't be found this way, as it can in an account-wide
    /// history. Outside a restore none exists without a rollback: the executor journals the
    /// attempt and writes its ledger entry and claim opening in one batch before the handoff
    /// (Paykit spec 8.3 step 3, 7.2), and a ledger that drops an entry the executor kept is a
    /// rollback the kept ledger version catches (Paykit spec 8.3, Last ledger version).
    ///
    /// After a confirmed resume (`resumed`, the attempts it counted spent for good) the
    /// lookups answer only for attempts this installation journaled after it (Paykit spec
    /// 8.3, Resuming on confirmation): an attempt the resume counted is asked nothing, and
    /// neither is one another installation of the App ID wrote since, listed pending as above
    /// ([`Self::later_attempts_of_others`]).
    pub(super) async fn own_attempts_inventory(
        &mut self,
        asset: &paykit_lib::Asset,
        ledger: &Ledger,
        resumed: Option<&HashSet<AttemptId>>,
    ) -> crate::Result<OwnInventory> {
        let declaration = self.rail.declaration();
        if !declaration.history || declaration.history_retention_ms.is_some() {
            return Ok((None, Vec::new()));
        }
        let mut others = Vec::new();
        let open = ledger
            .entries
            .iter()
            .filter(|entry| entry.outcome != Some(paykit_lib::allowances::EntryOutcome::Done))
            .map(|entry| {
                (
                    entry.attempt_id,
                    entry.obligation,
                    &entry.asset,
                    &entry.value,
                )
            });
        let compacted = ledger
            .failed
            .iter()
            .map(|item| (item.attempt_id, item.obligation, asset, &item.value));
        let mut handoffs = Vec::new();
        let mut unjournaled = Vec::new();
        let mut answered = true;
        let later: HashSet<AttemptId> = match resumed {
            Some(spent) => Box::pin(self.later_attempts_of_others(asset, ledger, spent))
                .await?
                .into_iter()
                .map(|(handoff, obligation)| {
                    others.push(obligation);
                    let id = handoff.attempt_id;
                    handoffs.push(handoff);
                    id
                })
                .collect(),
            None => HashSet::new(),
        };
        let mut no_word = later.clone();
        for (attempt_id, obligation, asset, value) in open.chain(compacted) {
            // A resume's counted attempt is asked nothing; another installation's later one
            // is listed pending above.
            if resumed.is_some_and(|spent| spent.contains(&attempt_id))
                || later.contains(&attempt_id)
            {
                continue;
            }
            // The method's answer goes through the one verdict on a handoff, as every reader's
            // does ([`Paykit::own_verdict`]): a resume's lookup of the attempt is taken from
            // its cache there, at most one per attempt per resume (Paykit spec 7.2).
            // No restore lost one of these: only an executor that was never restored asks here, or
            // one that resumed since, of its later attempts (Paykit spec 8.3).
            let Ok((verdict, shown)) = self.own_verdict(attempt_id, &obligation, false).await?
            else {
                answered = false;
                continue;
            };
            let answer = match (verdict, shown) {
                (crate::pay::Verdict::Paid(paid), _) => {
                    if !self
                        .keep_own_paid(attempt_id, obligation, paid.clone())
                        .await?
                    {
                        unjournaled.push((attempt_id, obligation));
                    }
                    Some(RailOutcome::Paid(paid))
                }
                // Shown running, or maybe made: the money may have moved, and the attempt
                // stays counted until a word that decides (Paykit spec 8.3).
                (crate::pay::Verdict::Running | crate::pay::Verdict::Doubt, _) => {
                    Some(RailOutcome::Pending)
                }
                // Authoritative evidence it wasn't made: failed, or an attempt made here the
                // method doesn't know (Paykit spec 8.3, Own lookups outside a restore).
                (crate::pay::Verdict::NotMade, Some(RailOutcome::Failed))
                | (crate::pay::Verdict::Refused(_), _) => Some(RailOutcome::Failed),
                (crate::pay::Verdict::NotMade, None)
                    if self.made_here(&attempt_id, &obligation).await? =>
                {
                    None
                }
                // No word that decides: the attempt stays reserved until it is `done`, and its
                // obligation isn't paid automatically meanwhile.
                (crate::pay::Verdict::NotMade | crate::pay::Verdict::NoWord, _) => {
                    others.push(obligation);
                    no_word.insert(attempt_id);
                    Some(RailOutcome::Pending)
                }
            };
            if let Some(outcome) = answer {
                handoffs.push(AllowanceHandoff {
                    attempt_id,
                    amount: paykit_lib::PaymentAmount {
                        value: value.clone(),
                        asset: asset.clone(),
                    },
                    outcome,
                });
            }
        }
        let inventory = Inventory { handoffs, no_word };
        Ok((answered.then_some((inventory, others)), unjournaled))
    }

    /// Keep the own method's paid answer for an attempt of this app's journal, with its
    /// proof, as the recheck of a failed entry keeps it (Paykit spec 7.2): the proof then
    /// goes to the payee, and a backup carries it in the attempt's facts. Every paid answer
    /// for an attempt the journal holds also leaves a sighting of the payment, one whose
    /// payment the pay flow still finishes included. Returns whether the journal holds the
    /// attempt: the caller keeps the sighting of one it doesn't, another installation's or one
    /// pruned, with its claim's deadline ([`Self::own_attempts_inventory`]).
    async fn keep_own_paid(
        &mut self,
        attempt: AttemptId,
        obligation: [u8; 32],
        paid: crate::rail::RailPaid,
    ) -> crate::Result<bool> {
        let Some(mut entry) = self.journal_entry_on(&attempt, &obligation).await? else {
            return Ok(false);
        };
        let source = crate::journal::PaidSource::PaidHistory;
        if !self
            .held_sighting(&attempt, obligation)
            .await?
            .is_some_and(|seen| seen.source.standing() >= source.standing())
        {
            self.saw_paid(&attempt, obligation, source, entry.deadline)
                .await?;
        }
        // A payment still in progress, handed off and not restored, learns the proof now, as
        // the resume's own lookup of it would ([`Paykit::journal_method_answer`]): a backup
        // taken before the next resume carries it, for a method whose history doesn't
        // survive a restore (Paykit spec 7.2).
        if matches!(
            entry.stage,
            crate::journal::Stage::Paying | crate::journal::Stage::RailFailed
        ) && !entry.restored
            && entry.offline.is_none()
        {
            self.learn_paid(&mut entry, paid.proof, paid.paid_at_ms)
                .await?;
            self.resume_lookups.learn(attempt);
            return Ok(true);
        }
        // A finished entry learns the proof now ([`Self::keep_paid_answer`]), its claim
        // showing `failed` as the recheck reads it, so a backup carries it whenever the resume
        // stops; during a resume the recheck then writes its outcome and sends the proof, in
        // the same resume (Paykit spec 7.2). A writer of this attempt's failure finds the
        // sighting above and writes nothing.
        if entry.stage == crate::journal::Stage::Finished {
            entry.failed_on_claim = crate::pay::failed_on_claim_when_paid(&entry);
        }
        let deadline = entry.deadline;
        self.keep_paid_answer(&obligation, attempt, Some(entry), paid, deadline, false)
            .await?;
        Ok(true)
    }
}

/// What the payment method's history shows of an attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MethodShows {
    /// The history doesn't list it.
    Nothing,
    /// Failed.
    Failed,
    /// Still pending.
    Pending,
    /// No word that decides, on an attempt that may be another installation's: it counts
    /// as pending does (Paykit spec 8.3, Own lookups outside a restore, Resuming on
    /// confirmation), and says nothing against a failure the wallet decided.
    NoWord,
    /// Paid.
    Paid,
}

impl From<&RailOutcome> for MethodShows {
    fn from(outcome: &RailOutcome) -> Self {
        match outcome {
            RailOutcome::Failed => Self::Failed,
            RailOutcome::Pending => Self::Pending,
            RailOutcome::Paid(_) => Self::Paid,
        }
    }
}

/// What this app holds of an attempt's claim.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClaimShows {
    /// The claim, or the attempt in it, is gone, or nothing verifies what it shows.
    Gone,
    /// The freshest state this app verifies against the attempt's signed opening and
    /// outcomes; a later signed `done` wins over a read that lags.
    Verified(ClaimState),
    /// A signed `done` this app holds, without the opening it follows.
    SignedDone,
    /// `done`, which only the read shows: nothing signed verifies it.
    ShownDone,
}

/// Everything this app holds of one attempt the ledger lists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Seen {
    claim: ClaimShows,
    /// A payer proof of the attempt in a dated write of the current payer record.
    dated_proof: bool,
    /// A payer proof of the attempt that can't be dated now: only this app's copy of the
    /// record holds it, or its write isn't held.
    undated_proof: bool,
    /// This installation saw the payment made before, by a strong source, and keeps that
    /// sighting ([`Paykit::paid_seen`]); a weak one is none (Paykit spec 7.2, "Failed means
    /// definitively not paid"). A read asks for it only where it can change the verdict.
    sighted: bool,
    method: MethodShows,
}

/// One verdict on an attempt, which both the usage count and the ledger write take.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Verdict {
    /// The evidence usage counts by.
    counts: AttemptEvidence,
    /// The evidence an outcome copied into the ledger may rest on.
    writes: AttemptEvidence,
}

/// The verdict on an attempt (Paykit spec 8.3, `failed` releases: "an attempt whose outcome
/// is `failed` releases its reservation"; "a claim or ledger entry that later shows `done`,
/// or a payer record holding a proof of this attempt naming this Allowance, counts it as
/// spent again"). Anything this app holds that says the money moved counts the attempt
/// spent: a proof, dated or not, a claim showing `done`, signed or only read, or the
/// method's history showing it paid, and a strong sighting this installation keeps of an
/// earlier one ([`crate::journal::PaidSource::is_strong`]); counting a payment that may have
/// been made is the safe answer. Only what another installation can check is written: a
/// dated proof or a signed `done`. A payment counted spent on anything else writes nothing,
/// so no ledger write ever records `failed` for an attempt this app counts paid. Without
/// such evidence, the failure the wallet recorded releases, as the spec says the wallet
/// decides, unless this executor's own method still reports the attempt pending: then it
/// stays reserved and no `failed` is copied until the method answers (Paykit spec 8.3,
/// Pending holds a failure). An attempt the method gives no word on stays reserved too, but
/// its `failed` is copied (Paykit spec 8.3, Outcomes in the ledger): once its claim is gone,
/// only the ledger tells that failure. A weak sighting kept from before is no such evidence: it
/// neither counts the attempt nor stops its `failed` (Paykit spec 7.2, "Failed means
/// definitively not paid").
fn attempt_verdict(seen: Seen) -> Verdict {
    let claim = match seen.claim {
        ClaimShows::Verified(state) => Some(state),
        ClaimShows::SignedDone => Some(ClaimState::Done),
        ClaimShows::ShownDone | ClaimShows::Gone => None,
    };
    let provable = seen.dated_proof || claim == Some(ClaimState::Done);
    let method_paid = match seen.method {
        MethodShows::Paid => true,
        MethodShows::Nothing | MethodShows::Failed | MethodShows::Pending | MethodShows::NoWord => {
            false
        }
    };
    let paid = provable
        || seen.undated_proof
        || seen.sighted
        || seen.claim == ClaimShows::ShownDone
        || method_paid;
    let (method_pending, reported_pending) = match seen.method {
        MethodShows::Pending => (true, true),
        MethodShows::NoWord => (true, false),
        MethodShows::Nothing | MethodShows::Failed | MethodShows::Paid => (false, false),
    };
    let counts = AttemptEvidence {
        claim,
        paid,
        method_pending,
    };
    let writes = match (paid, provable, reported_pending) {
        // Counted paid on evidence another installation can't check, or a failure its method
        // still reports pending: nothing is written.
        (true, false, _) | (false, _, true) => AttemptEvidence::default(),
        (true, true, _) | (false, _, false) => AttemptEvidence {
            claim,
            paid: seen.dated_proof,
            method_pending: false,
        },
    };
    Verdict { counts, writes }
}

// Each input is a separate piece of evidence the count must see, named so a caller can't
// leave one out unnoticed; bundling them would hide which one a caller lacks.
#[allow(clippy::too_many_arguments)]
fn reconciled_usage(
    inventory: impl Into<Inventory>,
    terms: &AllowanceTerms,
    ledger: &Ledger,
    claims: &HashMap<AttemptId, ReservationClaim>,
    unverified: &HashMap<AttemptId, ClaimShows>,
    retired: &mut HashMap<AttemptId, compaction::Retired>,
    dated: HashMap<AttemptId, AttemptEvidence>,
    undated: &HashSet<AttemptId>,
    sighted: &HashSet<AttemptId>,
    at: u64,
) -> Option<Accounting> {
    let mut unclassified = Vec::new();
    let mut seen = HashSet::new();
    let mut methods = HashMap::new();
    for entry in &ledger.entries {
        if claims
            .get(&entry.attempt_id)
            .is_some_and(|claim| claim.obligation != entry.obligation)
        {
            return None;
        }
    }
    let proved = |id: &AttemptId| {
        dated.get(id).is_some_and(|fact| fact.paid)
            || undated.contains(id)
            || sighted.contains(id)
            || matches!(
                unverified.get(id),
                Some(ClaimShows::SignedDone | ClaimShows::ShownDone)
            )
    };
    let Inventory { handoffs, no_word } = inventory.into();
    for handoff in handoffs {
        let id = handoff.attempt_id;
        if !seen.insert(id) {
            return None;
        }
        let entry = ledger.entries.iter().find(|e| e.attempt_id == id);
        let failed = ledger.failed.iter().find(|f| f.attempt_id == id);
        let member = entry
            .map(|e| (&e.obligation, &e.asset, &e.value))
            .or_else(|| failed.map(|f| (&f.obligation, &terms.asset, &f.value)));
        let Some((obligation, asset, value)) = member else {
            if let Some(entry) = retired.get(&id).filter(|entry| {
                matches!(&handoff.outcome, RailOutcome::Failed)
                    || matches!(
                        (entry, &handoff.outcome),
                        (
                            compaction::Retired::PreviouslyFailed(_),
                            RailOutcome::Paid(_)
                        )
                    )
            }) {
                // The authenticated ledger transition already counted this reservation
                // as paid. The same transfer can still show failed in the method's
                // inventory or subsequently agree with the copied claim.
                let (asset, value) = match entry {
                    compaction::Retired::Paid(e) => (&e.asset, &e.value),
                    compaction::Retired::PreviouslyFailed(e) => (&terms.asset, &e.value),
                };
                if &handoff.amount.asset != asset || &handoff.amount.value != value {
                    return None;
                }
                retired.remove(&id);
                continue;
            }
            unclassified.push(handoff);
            continue;
        };
        let claim = claims.get(&id);
        // A proof or a `done` accounts for the payment and counts it spent; a `failed` the
        // ledger records, an entry's own or a compacted item, accounts for it as the failure
        // the wallet decided, also once its claim is gone (Paykit spec 8.3, `failed`
        // releases); and an entry without an outcome whose claim is gone spends, whatever
        // the method shows (Paykit wire 5.5, Counting).
        let payer_proved = proved(&id);
        let recorded_failure = failed.is_some()
            || entry.is_some_and(|entry| {
                entry.outcome == Some(paykit_lib::allowances::EntryOutcome::Failed)
            });
        let without_outcome = entry.is_some_and(|entry| entry.outcome.is_none());
        if claim.is_some_and(|claim| *obligation != claim.obligation)
            || (claim.is_none() && !payer_proved && !recorded_failure && !without_outcome)
            || asset != &handoff.amount.asset
            || value != &handoff.amount.value
        {
            return None;
        }
        let shows = if no_word.contains(&id) {
            MethodShows::NoWord
        } else {
            MethodShows::from(&handoff.outcome)
        };
        methods.insert(id, shows);
        match failed {
            None => {}
            // A compacted failure the method's history shows paid counts spent, once, through
            // the verdict below and the sighting that history leaves; one it shows failed
            // releases, and one it shows pending stays reserved in the lifetime amount, while
            // its claim shows the failure and after the claim is gone (Paykit spec 8.3,
            // `failed` releases and Pending holds a failure; Paykit wire 5.5, Counting). A
            // claim that still shows the attempt open or `unknown`, or a view that can't show
            // whether the claim is gone, holds the ledger, unless a proof or a `done` shows it
            // paid.
            Some(_) => {
                let settled =
                    payer_proved || claim.is_some_and(|claim| claim.state == ClaimState::Done);
                let failed_claim =
                    claim.is_some_and(|claim| matches!(claim.state, ClaimState::Failed { .. }));
                // Gone only when no read shows anything of it: an unverified or uncertain view
                // is kept in `unverified`.
                let claim_gone = claim.is_none() && !unverified.contains_key(&id);
                match &handoff.outcome {
                    RailOutcome::Paid(_) => {}
                    RailOutcome::Failed | RailOutcome::Pending
                        if settled || failed_claim || claim_gone => {}
                    RailOutcome::Failed | RailOutcome::Pending => return None,
                }
            }
        }
    }
    // A compacted failure the method doesn't list releases as the counting rule says, unless
    // its claim still shows the attempt open or `unknown`, or a read can't show whether the
    // claim is gone: that holds the ledger, as for one the method lists, unless a proof or
    // a payment seen shows it paid (Paykit spec 8.3, Not listed).
    for item in &ledger.failed {
        let id = item.attempt_id;
        if methods.contains_key(&id)
            || proved(&id)
            || sighted.contains(&id)
            || undated.contains(&id)
        {
            continue;
        }
        let open_claim = claims
            .get(&id)
            .is_some_and(|claim| matches!(claim.state, ClaimState::Open | ClaimState::Unknown));
        let uncertain = claims.get(&id).is_none() && unverified.get(&id) == Some(&ClaimShows::Gone);
        if open_claim || uncertain {
            return None;
        }
    }
    // One verdict per attempt the ledger lists, for the count and the write alike.
    let mut counts = HashMap::new();
    let mut writes = HashMap::new();
    for id in ledger
        .entries
        .iter()
        .map(|entry| entry.attempt_id)
        .chain(ledger.failed.iter().map(|item| item.attempt_id))
    {
        let claim = match (claims.get(&id), unverified.get(&id)) {
            (Some(claim), _) => ClaimShows::Verified(claim.state),
            (None, Some(shown)) => *shown,
            (None, None) => ClaimShows::Gone,
        };
        let verdict = attempt_verdict(Seen {
            claim,
            dated_proof: dated.get(&id).is_some_and(|fact| fact.paid),
            undated_proof: undated.contains(&id),
            sighted: sighted.contains(&id),
            method: methods.get(&id).copied().unwrap_or(MethodShows::Nothing),
        });
        counts.insert(id, verdict.counts);
        writes.insert(id, verdict.writes);
    }
    Some(Accounting {
        counted: usage(terms, ledger, &counts, at).ok()?,
        unclassified,
        writes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rail::FakeRail;
    use paykit_lib::allowances::{check_limits, LedgerEntry, LimitKind};
    use paykit_lib::{
        AllowanceId, Asset, Decimal, PaymentAmount, PaymentEndpointIdentifier,
        PaymentEndpointPayload,
    };
    use pubky_dispatch_client::clock::TestClock;
    use std::sync::Arc;

    #[test]
    fn test_resume_lookups_end_with_their_resume_however_it_ends() {
        // A resume's lookups last only while it runs, a cancelled resume included, whose
        // guard drops with its future (Paykit spec 7.2).
        let lookups = ResumeLookups::default();
        let id = AttemptId::from_bytes([5; 16]);
        lookups.note(id, Ok(Some(RailOutcome::Failed)));
        lookups.learn(id);
        assert!(lookups.get(&id).is_none());
        assert!(!lookups.learned_paid(&id));
        let guard = lookups.start();
        assert!(lookups.active());
        lookups.note(id, Ok(Some(RailOutcome::Failed)));
        assert_eq!(lookups.get(&id), Some(Ok(Some(RailOutcome::Failed))));
        lookups.learn(id);
        assert!(lookups.learned_paid(&id));
        drop(guard);
        assert!(lookups.get(&id).is_none());
        assert!(!lookups.learned_paid(&id));
        assert!(!lookups.active());
    }

    #[test]
    fn test_grant_uses_the_proposals_authenticated_generation_interval() {
        assert!(in_grant_history(2, 2, Some(1)));
        assert!(in_grant_history(1, 2, None));
        assert!(!in_grant_history(3, 2, None));
        assert!(!in_grant_history(1, 2, Some(1)));
    }

    async fn read_usage(
        rail: &dyn Rail,
        payer: [u8; 32],
        terms: &AllowanceTerms,
        ledger: &Ledger,
        claims: &HashMap<AttemptId, ReservationClaim>,
        at: u64,
    ) -> Option<Accounting> {
        reconciled_usage(
            wallet_history(rail, payer).await.flatten()?,
            terms,
            ledger,
            claims,
            &HashMap::new(),
            &mut HashMap::new(),
            HashMap::new(),
            &HashSet::new(),
            &HashSet::new(),
            at,
        )
    }
    #[test]
    fn test_allowance_verdict_counts_and_writes_as_the_table_says() {
        use crate::journal::PaidSource;
        use paykit_lib::allowances::{record_outcomes, CompactedFailed, EntryOutcome, LedgerEntry};
        use Claim::*;
        use Held::*;
        use Method::*;
        use Proof::*;
        use Written::*;

        #[derive(Clone, Copy, Debug)]
        enum Held {
            Recorded,
            Unset,
            Compacted,
        }
        #[derive(Clone, Copy, Debug)]
        enum Method {
            NotListed,
            HistFailed,
            HistPending,
            HistPaid,
        }
        #[derive(Clone, Copy, Debug)]
        enum Claim {
            Gone,
            VFailed,
            VDone,
            VOpen,
            VUnknown,
            SignedDone,
            ShownDone,
        }
        #[derive(Clone, Copy, Debug)]
        enum Proof {
            Absent,
            Dated,
            Undated,
        }
        /// What the ledger holds for the attempt after the copy.
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Written {
            /// An entry with no outcome.
            Unset_,
            /// An entry, or a compacted item, holding `failed`.
            Failed_,
            /// An entry holding `done`, or a compacted item moved into the paid totals.
            Done_,
        }
        /// The whole ledger holds: no usage.
        const HOLD: Option<(&str, &str, Written)> = None;
        // The sighting this installation keeps of the payment, as it was first seen made
        // ([`Paykit::paid_seen`]): none, a strong source, or a weak one a record kept from
        // before holds.
        const UNSEEN: Option<PaidSource> = None;
        const S_PROOF: Option<PaidSource> = Some(PaidSource::MethodProof);
        const S_HISTORY: Option<PaidSource> = Some(PaidSource::PaidHistory);
        const S_SIGNED: Option<PaidSource> = Some(PaidSource::SignedDone);
        const S_DATED: Option<PaidSource> = Some(PaidSource::PayerProof { dated: true });
        const W_SHOWN: Option<PaidSource> = Some(PaidSource::ClaimShowsDone);
        const W_UNDATED: Option<PaidSource> = Some(PaidSource::PayerProof { dated: false });

        // (held, method, claim, proof, sighting) => (lifetime, reserved amount, written)
        type Row = (Held, Method, Claim, Proof, Option<PaidSource>);
        type Expected = Option<(&'static str, &'static str, Written)>;
        let rows: &[(Row, Expected)] = &[
            // An entry's own `failed`: it releases unless something says the money moved.
            (
                (Recorded, NotListed, Gone, Absent, UNSEEN),
                Some(("0", "0", Failed_)),
            ),
            (
                (Recorded, HistFailed, Gone, Absent, UNSEEN),
                Some(("0", "0", Failed_)),
            ),
            // The method still reports it pending: the failure stays reserved, and nothing
            // more is written, until the method answers (Paykit spec 8.3, Pending holds a
            // failure).
            (
                (Recorded, HistPending, VFailed, Absent, UNSEEN),
                Some(("70", "70", Failed_)),
            ),
            (
                (Recorded, HistPaid, VFailed, Absent, UNSEEN),
                Some(("70", "0", Failed_)),
            ),
            (
                (Recorded, NotListed, VFailed, Dated, UNSEEN),
                Some(("70", "0", Done_)),
            ),
            (
                (Recorded, NotListed, VFailed, Undated, UNSEEN),
                Some(("70", "0", Failed_)),
            ),
            (
                (Recorded, NotListed, SignedDone, Absent, UNSEEN),
                Some(("70", "0", Done_)),
            ),
            // A restore holds the ledger before it gets here: of an entry, a read showing
            // `done` without its bound opening holds it.
            (
                (Recorded, NotListed, ShownDone, Absent, UNSEEN),
                Some(("70", "0", Failed_)),
            ),
            (
                (Recorded, NotListed, VDone, Absent, UNSEEN),
                Some(("70", "0", Done_)),
            ),
            // The read shows `failed`, but a strong sighting is held: something once showed
            // the payment made, and no longer does. It ends counted, never released.
            (
                (Recorded, HistFailed, VFailed, Absent, S_PROOF),
                Some(("70", "0", Failed_)),
            ),
            (
                (Recorded, HistFailed, VFailed, Absent, S_HISTORY),
                Some(("70", "0", Failed_)),
            ),
            (
                (Recorded, HistFailed, VFailed, Absent, S_SIGNED),
                Some(("70", "0", Failed_)),
            ),
            (
                (Recorded, HistFailed, VFailed, Absent, S_DATED),
                Some(("70", "0", Failed_)),
            ),
            // A weak sighting, an unsigned `done` or an undated proof once seen, counts for
            // nothing: the failure releases (Paykit spec 7.2, "Failed means definitively not
            // paid"; 8.3, `failed` releases).
            (
                (Recorded, HistFailed, VFailed, Absent, W_SHOWN),
                Some(("0", "0", Failed_)),
            ),
            (
                (Recorded, HistFailed, VFailed, Absent, W_UNDATED),
                Some(("0", "0", Failed_)),
            ),
            // But the method still reporting it pending holds it, as without one (Paykit spec
            // 8.3, Pending holds a failure).
            (
                (Recorded, HistPending, VFailed, Absent, W_SHOWN),
                Some(("70", "70", Failed_)),
            ),
            // No outcome yet: a verified failed claim writes `failed` only when nothing says paid.
            (
                (Unset, NotListed, VFailed, Absent, UNSEEN),
                Some(("0", "0", Failed_)),
            ),
            (
                (Unset, HistPending, VFailed, Absent, UNSEEN),
                Some(("70", "70", Unset_)),
            ),
            (
                (Unset, NotListed, VFailed, Undated, UNSEEN),
                Some(("70", "0", Unset_)),
            ),
            (
                (Unset, HistPaid, VFailed, Absent, UNSEEN),
                Some(("70", "0", Unset_)),
            ),
            (
                (Unset, NotListed, VFailed, Absent, S_SIGNED),
                Some(("70", "0", Unset_)),
            ),
            // A weak sighting doesn't stop the verified failure from being written.
            (
                (Unset, NotListed, VFailed, Absent, W_SHOWN),
                Some(("0", "0", Failed_)),
            ),
            (
                (Unset, HistPending, VFailed, Absent, W_UNDATED),
                Some(("70", "70", Unset_)),
            ),
            (
                (Unset, NotListed, VFailed, Dated, UNSEEN),
                Some(("70", "0", Done_)),
            ),
            (
                (Unset, NotListed, VOpen, Absent, UNSEEN),
                Some(("70", "70", Unset_)),
            ),
            (
                (Unset, NotListed, VUnknown, Absent, UNSEEN),
                Some(("70", "70", Unset_)),
            ),
            (
                (Unset, NotListed, Gone, Absent, UNSEEN),
                Some(("70", "0", Unset_)),
            ),
            // Its claim gone, an entry without an outcome spends, whatever the method shows
            // (Paykit wire 5.5, Counting).
            (
                (Unset, HistFailed, Gone, Absent, UNSEEN),
                Some(("70", "0", Unset_)),
            ),
            (
                (Unset, NotListed, SignedDone, Absent, UNSEEN),
                Some(("70", "0", Done_)),
            ),
            // A restore holds the ledger before it gets here: of an entry, a read showing
            // `done` without its bound opening holds it.
            (
                (Unset, NotListed, ShownDone, Absent, UNSEEN),
                Some(("70", "0", Unset_)),
            ),
            // A compacted failure releases on the method's failed answer, stays reserved on a
            // pending one and spends on a paid one, with its claim showing the failure or
            // gone (Paykit spec 8.3; wire 5.5); a proven payment moves into the totals.
            (
                (Compacted, NotListed, Gone, Absent, UNSEEN),
                Some(("0", "0", Failed_)),
            ),
            (
                (Compacted, HistFailed, VFailed, Absent, UNSEEN),
                Some(("0", "0", Failed_)),
            ),
            (
                (Compacted, HistFailed, Gone, Absent, UNSEEN),
                Some(("0", "0", Failed_)),
            ),
            (
                (Compacted, HistPending, VFailed, Absent, UNSEEN),
                Some(("70", "70", Failed_)),
            ),
            (
                (Compacted, HistPending, Gone, Absent, UNSEEN),
                Some(("70", "70", Failed_)),
            ),
            (
                (Compacted, HistPaid, Gone, Absent, UNSEEN),
                Some(("70", "0", Failed_)),
            ),
            // A claim still showing the attempt open doesn't agree with the ledger's failure.
            ((Compacted, HistFailed, VOpen, Absent, UNSEEN), HOLD),
            ((Compacted, HistPending, VOpen, Absent, UNSEEN), HOLD),
            // The method's history showing it paid counts it spent, with nothing to write.
            (
                (Compacted, HistPaid, VFailed, Absent, UNSEEN),
                Some(("70", "0", Failed_)),
            ),
            (
                (Compacted, HistPaid, Gone, Absent, S_HISTORY),
                Some(("70", "0", Failed_)),
            ),
            (
                (Compacted, HistPaid, Gone, Absent, W_SHOWN),
                Some(("70", "0", Failed_)),
            ),
            (
                (Compacted, NotListed, VFailed, Dated, UNSEEN),
                Some(("70", "0", Done_)),
            ),
            (
                (Compacted, NotListed, SignedDone, Absent, UNSEEN),
                Some(("70", "0", Done_)),
            ),
            (
                (Compacted, NotListed, ShownDone, Absent, UNSEEN),
                Some(("70", "0", Failed_)),
            ),
            (
                (Compacted, NotListed, VFailed, Undated, UNSEEN),
                Some(("70", "0", Failed_)),
            ),
            (
                (Compacted, NotListed, VFailed, Absent, S_DATED),
                Some(("70", "0", Failed_)),
            ),
            (
                (Compacted, NotListed, VFailed, Absent, W_UNDATED),
                Some(("0", "0", Failed_)),
            ),
        ];

        let terms = AllowanceTerms::from_json(&serde_json::json!({
            "asset":"btc","lifetime_amount_limit":"100","period_limits":[],
            "per_payment_amount":null,"active_from":null,"expires_at":null,
            "allowed_payment_endpoint_identifiers":null
        }))
        .unwrap();
        let id = AttemptId::from_bytes([5; 16]);
        let obligation = [6; 32];
        let value = Decimal::new("70").unwrap();
        for &((held, method, claim, proof, sighting), expected) in rows {
            let case = format!("{held:?} {method:?} {claim:?} {proof:?} {sighting:?}");
            let mut ledger = Ledger::empty(
                [7; 32],
                AllowanceId::new("4b3fb324-091b-47da-a7ad-46b3a07d0409").unwrap(),
                [8; 32],
            );
            let entry = |outcome| LedgerEntry {
                obligation,
                attempt_id: id,
                value: value.clone(),
                asset: terms.asset.clone(),
                at: 1_000,
                outcome,
            };
            match held {
                Recorded => ledger.entries.push(entry(Some(EntryOutcome::Failed))),
                Unset => ledger.entries.push(entry(None)),
                Compacted => {
                    ledger.failed.push(CompactedFailed {
                        obligation,
                        attempt_id: id,
                        value: value.clone(),
                    });
                    ledger.spent = Some(Decimal::new("0").unwrap());
                }
            }
            let verified = |state| HashMap::from([(id, ReservationClaim { obligation, state })]);
            let failed = ClaimState::Failed { by_owner: false };
            let (claims, unverified) = match claim {
                Gone => (HashMap::new(), HashMap::new()),
                VFailed => (verified(failed), HashMap::new()),
                VDone => (verified(ClaimState::Done), HashMap::new()),
                VOpen => (verified(ClaimState::Open), HashMap::new()),
                VUnknown => (verified(ClaimState::Unknown), HashMap::new()),
                SignedDone => (
                    HashMap::new(),
                    HashMap::from([(id, ClaimShows::SignedDone)]),
                ),
                ShownDone => (HashMap::new(), HashMap::from([(id, ClaimShows::ShownDone)])),
            };
            let outcome = match method {
                NotListed => None,
                HistFailed => Some(RailOutcome::Failed),
                HistPending => Some(RailOutcome::Pending),
                HistPaid => Some(RailOutcome::Paid(crate::rail::RailPaid {
                    proof: serde_json::Map::new(),
                    paid_at_ms: None,
                })),
            };
            let inventory: Vec<_> = outcome
                .map(|outcome| AllowanceHandoff {
                    attempt_id: id,
                    amount: PaymentAmount {
                        asset: terms.asset.clone(),
                        value: value.clone(),
                    },
                    outcome,
                })
                .into_iter()
                .collect();
            let dated = match proof {
                Dated => HashMap::from([(
                    id,
                    AttemptEvidence {
                        paid: true,
                        ..Default::default()
                    },
                )]),
                Absent | Undated => HashMap::new(),
            };
            let undated = match proof {
                Undated => HashSet::from([id]),
                Absent | Dated => HashSet::new(),
            };
            // As [`Paykit::paid_seen`] reads a kept sighting: a strong one only.
            let seen: HashSet<_> = sighting
                .filter(|source| source.is_strong())
                .map(|_| id)
                .into_iter()
                .collect();
            let accounting = reconciled_usage(
                inventory,
                &terms,
                &ledger,
                &claims,
                &unverified,
                &mut HashMap::new(),
                dated,
                &undated,
                &seen,
                1_000_000,
            );
            let got = accounting.map(|accounting| {
                // The actual write: what the ledger holds after the outcomes are copied.
                let next = record_outcomes(&terms, &ledger, &accounting.writes)
                    .unwrap()
                    .unwrap_or_else(|| ledger.clone());
                let written = match (next.entries.first(), next.failed.is_empty()) {
                    (Some(entry), _) => match entry.outcome {
                        None => Unset_,
                        Some(EntryOutcome::Failed) => Failed_,
                        Some(EntryOutcome::Done) => Done_,
                    },
                    (None, false) => Failed_,
                    (None, true) => Done_,
                };
                let usage = accounting.counted;
                (
                    usage.lifetime().as_str().to_owned(),
                    usage.reserved_amount().as_str().to_owned(),
                    written,
                )
            });
            let expected = expected.map(|(lifetime, reserved, written)| {
                (lifetime.to_owned(), reserved.to_owned(), written)
            });
            assert_eq!(got, expected, "{case}");
        }
    }

    #[test]
    fn test_executor_entry_without_outcome_spends_once_its_claim_is_gone() {
        // An entry without an outcome whose claim is gone spends, whatever the method's
        // history shows of it (Paykit wire 5.5, Counting).
        let terms = AllowanceTerms::from_json(&serde_json::json!({
            "asset":"btc","lifetime_amount_limit":"100","period_limits":[],
            "per_payment_amount":null,"active_from":null,"expires_at":null,
            "allowed_payment_endpoint_identifiers":null
        }))
        .unwrap();
        let mut ledger = Ledger::empty(
            [7; 32],
            AllowanceId::new("4b3fb324-091b-47da-a7ad-46b3a07d0409").unwrap(),
            [8; 32],
        );
        let id = AttemptId::from_bytes([5; 16]);
        let value = Decimal::new("70").unwrap();
        ledger.entries.push(LedgerEntry {
            obligation: [6; 32],
            attempt_id: id,
            value: value.clone(),
            asset: terms.asset.clone(),
            at: 1_000,
            outcome: None,
        });
        for outcome in [RailOutcome::Failed, RailOutcome::Pending] {
            let accounting = reconciled_usage(
                vec![AllowanceHandoff {
                    attempt_id: id,
                    amount: PaymentAmount {
                        asset: terms.asset.clone(),
                        value: value.clone(),
                    },
                    outcome,
                }],
                &terms,
                &ledger,
                &HashMap::new(),
                &HashMap::new(),
                &mut HashMap::new(),
                HashMap::new(),
                &HashSet::new(),
                &HashSet::new(),
                100_000_000,
            )
            .unwrap();
            assert_eq!(accounting.counted.lifetime().as_str(), "70");
            let counted = &accounting.counted;
            assert_eq!((counted.spent(), counted.reserved()), (1, 0));
        }
    }

    #[test]
    fn test_executor_compacted_method_failure_releases_with_or_without_its_claim() {
        use paykit_lib::allowances::CompactedFailed;
        let terms = AllowanceTerms::from_json(&serde_json::json!({
            "asset":"btc","lifetime_amount_limit":"100","period_limits":[],
            "per_payment_amount":null,"active_from":null,"expires_at":null,
            "allowed_payment_endpoint_identifiers":null
        }))
        .unwrap();
        let mut ledger = Ledger::empty(
            [7; 32],
            AllowanceId::new("4b3fb324-091b-47da-a7ad-46b3a07d0409").unwrap(),
            [8; 32],
        );
        let id = AttemptId::from_bytes([5; 16]);
        let value = Decimal::new("70").unwrap();
        ledger.failed.push(CompactedFailed {
            obligation: [6; 32],
            attempt_id: id,
            value: value.clone(),
        });
        ledger.spent = Some(Decimal::new("0").unwrap());
        let claims = HashMap::from([(
            id,
            ReservationClaim {
                obligation: [6; 32],
                state: ClaimState::Failed { by_owner: true },
            },
        )]);
        let handoff = AllowanceHandoff {
            attempt_id: id,
            amount: PaymentAmount {
                asset: terms.asset.clone(),
                value,
            },
            outcome: RailOutcome::Failed,
        };
        let read = |handoff, claims: &HashMap<_, _>| {
            reconciled_usage(
                vec![handoff],
                &terms,
                &ledger,
                claims,
                &HashMap::new(),
                &mut HashMap::new(),
                HashMap::new(),
                &HashSet::new(),
                &HashSet::new(),
                100_000_000,
            )
        };
        // The verified failure releases the 70, whichever own app wrote it (Paykit spec
        // 8.3, `failed` releases), and the method's history agrees.
        let accounting = read(handoff.clone(), &claims).unwrap();
        assert_eq!(accounting.counted.lifetime().as_str(), "0");
        assert!(accounting.unclassified.is_empty());
        let by_another = HashMap::from([(
            id,
            ReservationClaim {
                obligation: [6; 32],
                state: ClaimState::Failed { by_owner: false },
            },
        )]);
        let accounting = read(handoff.clone(), &by_another).unwrap();
        assert_eq!(accounting.counted.lifetime().as_str(), "0");
        assert!(accounting.unclassified.is_empty());
        // Once the claim is gone the recorded failure still releases (Paykit wire 5.5,
        // Counting).
        let accounting = read(handoff.clone(), &HashMap::new()).unwrap();
        assert_eq!(accounting.counted.lifetime().as_str(), "0");
        let open = HashMap::from([(
            id,
            ReservationClaim {
                obligation: [6; 32],
                state: ClaimState::Open,
            },
        )]);
        assert!(read(handoff.clone(), &open).is_none());
        // A view that can't show whether the claim is gone, kept as shown, holds.
        let uncertain = reconciled_usage(
            vec![handoff.clone()],
            &terms,
            &ledger,
            &HashMap::new(),
            &HashMap::from([(id, ClaimShows::Gone)]),
            &mut HashMap::new(),
            HashMap::new(),
            &HashSet::new(),
            &HashSet::new(),
            100_000_000,
        );
        assert!(uncertain.is_none());
        // The same holds when the method doesn't list the attempt: a claim still open, or
        // a view that can't show whether it is gone, holds; a claim cleanly gone releases
        // (Paykit spec 8.3, Not listed).
        let not_listed = |claims: &HashMap<_, _>, unverified: &HashMap<_, _>| {
            reconciled_usage(
                Vec::new(),
                &terms,
                &ledger,
                claims,
                unverified,
                &mut HashMap::new(),
                HashMap::new(),
                &HashSet::new(),
                &HashSet::new(),
                100_000_000,
            )
        };
        assert!(not_listed(&open, &HashMap::new()).is_none());
        assert!(not_listed(&HashMap::new(), &HashMap::from([(id, ClaimShows::Gone)])).is_none());
        let gone = not_listed(&HashMap::new(), &HashMap::new()).unwrap();
        assert_eq!(gone.counted.lifetime().as_str(), "0");
        let mut different = handoff.clone();
        different.amount.value = Decimal::new("69").unwrap();
        assert!(read(different, &claims).is_none());
        // The method's history showing it paid counts it spent, once, and nothing waits for
        // the payer's own proof (Paykit spec 8.3, `failed` releases and Pending holds a
        // failure). A restore keeps a sighting of every payment a strong source shows made,
        // that history's paid answer included, as here.
        let read_sighted = |handoff: AllowanceHandoff, claims: &HashMap<_, _>| {
            reconciled_usage(
                vec![handoff],
                &terms,
                &ledger,
                claims,
                &HashMap::new(),
                &mut HashMap::new(),
                HashMap::new(),
                &HashSet::new(),
                &HashSet::from([id]),
                100_000_000,
            )
        };
        let mut paid = handoff.clone();
        paid.outcome = RailOutcome::Paid(crate::rail::RailPaid {
            proof: serde_json::Map::new(),
            paid_at_ms: None,
        });
        for accounting in [
            read(paid.clone(), &claims),
            read_sighted(paid.clone(), &claims),
            read_sighted(paid.clone(), &HashMap::new()),
        ] {
            let accounting = accounting.unwrap();
            assert_eq!(accounting.counted.lifetime().as_str(), "70");
            assert!(accounting.unclassified.is_empty());
        }
        // A history that showed it paid before and shows it failed now: the strong sighting
        // stays, so the failure isn't released.
        let accounting = read_sighted(handoff.clone(), &claims).unwrap();
        assert_eq!(accounting.counted.lifetime().as_str(), "70");
        assert!(accounting.unclassified.is_empty());
        let done = HashMap::from([(
            id,
            ReservationClaim {
                obligation: [6; 32],
                state: ClaimState::Done,
            },
        )]);
        let accounting = read_sighted(paid, &done).unwrap();
        assert_eq!(accounting.counted.lifetime().as_str(), "70");
        assert!(accounting.unclassified.is_empty());
        // The method's history still showing it pending keeps the 70 reserved in the
        // lifetime amount, with the claim showing the failure and once it is gone (Paykit
        // spec 8.3, Pending holds a failure).
        let mut pending = handoff;
        pending.outcome = RailOutcome::Pending;
        for claims in [&claims, &HashMap::new()] {
            let accounting = read(pending.clone(), claims).unwrap();
            assert_eq!(accounting.counted.lifetime().as_str(), "70");
        }
    }

    #[tokio::test]
    async fn test_account_history_charges_the_open_seventy_after_restore() {
        // The wallet clock runs behind the Dispatch that dated the reservation at 1,001.
        let clock = Arc::new(TestClock::new(16));
        let rail = FakeRail::with_clock(clock.clone());
        let payer = [3; 32];
        rail.set_history_payer(payer);
        let terms = AllowanceTerms {
            asset: Asset::new("btc").unwrap(),
            per_payment_amount: None,
            period_limits: vec![],
            lifetime_amount_limit: Some(Decimal::new("100").unwrap()),
            active_from: None,
            expires_at: None,
            allowed_payment_endpoint_identifiers: None,
        };
        let mut ledger = Ledger::empty(
            [7; 32],
            AllowanceId::new("4b3fb324-091b-47da-a7ad-46b3a07d0409").unwrap(),
            [8; 32],
        );
        clock.advance_ms(1);
        let id = AttemptId::from_bytes([5; 16]);
        let value = Decimal::new("70").unwrap();
        let obligation = [6; 32];
        ledger.entries.push(LedgerEntry {
            obligation,
            attempt_id: id,
            value: value.clone(),
            asset: terms.asset.clone(),
            at: 1_001,
            outcome: None,
        });
        // Open, unknown, done and a missing claim keep the 70 counted; a failure releases it.
        for (state, lifetime, reserved, spent, released) in [
            (Some(ClaimState::Open), "70", 1, 0, 0),
            (Some(ClaimState::Unknown), "70", 1, 0, 0),
            (Some(ClaimState::Done), "70", 0, 1, 0),
            (Some(ClaimState::Failed { by_owner: true }), "0", 0, 0, 1),
            (Some(ClaimState::Failed { by_owner: false }), "0", 0, 0, 1),
            (None, "70", 0, 1, 0),
        ] {
            let claims = state
                .map(|state| (id, ReservationClaim { obligation, state }))
                .into_iter()
                .collect();
            let usage = reconciled_usage(
                Vec::new(),
                &terms,
                &ledger,
                &claims,
                &HashMap::new(),
                &mut HashMap::new(),
                HashMap::new(),
                &HashSet::new(),
                &HashSet::new(),
                1_001,
            )
            .unwrap()
            .counted;
            assert_eq!(usage.lifetime().as_str(), lifetime, "{state:?}");
            assert_eq!(
                (usage.reserved(), usage.spent(), usage.released()),
                (reserved, spent, released),
                "{state:?}"
            );
        }
        rail.next(crate::rail::Behaviour::Hang);
        let outcome = rail
            .pay_outside(
                PaymentEndpointIdentifier::new("lightning").unwrap(),
                PaymentEndpointPayload::new("ln-test").unwrap(),
                PaymentAmount {
                    asset: terms.asset.clone(),
                    value,
                },
                id,
            )
            .await
            .unwrap();
        assert_eq!(outcome, RailOutcome::Pending);
        let in_flight = wallet_history(&rail, payer).await.flatten().unwrap();
        assert_eq!(in_flight[0].outcome, RailOutcome::Pending);
        clock.advance_ms(1);
        rail.settle(&id, true);
        let history = wallet_history(&rail, payer).await.flatten().unwrap();
        let RailOutcome::Paid(paid) = &history[0].outcome else {
            panic!("settled")
        };
        assert_eq!(paid.paid_at_ms, Some(18));
        let claims = HashMap::from([(
            id,
            ReservationClaim {
                obligation,
                state: ClaimState::Open,
            },
        )]);
        let Accounting {
            counted,
            unclassified,
            ..
        } = read_usage(&rail, payer, &terms, &ledger, &claims, 1_001)
            .await
            .unwrap();
        assert!(unclassified.is_empty());
        assert_eq!(counted.lifetime().as_str(), "70");
        // 10 more reserved that the history doesn't show count beside the paid 70.
        let later = AttemptId::from_bytes([9; 16]);
        let mut both = ledger.clone();
        both.entries.push(LedgerEntry {
            obligation: [4; 32],
            attempt_id: later,
            value: Decimal::new("10").unwrap(),
            asset: terms.asset.clone(),
            at: 1_001,
            outcome: None,
        });
        let mut two = claims.clone();
        two.insert(
            later,
            ReservationClaim {
                obligation: [4; 32],
                state: ClaimState::Open,
            },
        );
        let mixed = read_usage(&rail, payer, &terms, &both, &two, 1_001)
            .await
            .unwrap();
        assert_eq!(mixed.counted.lifetime().as_str(), "80");
        assert_eq!(mixed.counted.reserved_amount().as_str(), "10");
        assert_eq!(
            check_limits(&terms, &counted, &Decimal::new("31").unwrap()),
            Err(LimitKind::Lifetime)
        );
        assert!(check_limits(&terms, &counted, &Decimal::new("30").unwrap()).is_ok());
        // Its claim gone, the entry without an outcome spends (Paykit wire 5.5, Counting).
        let gone = read_usage(&rail, payer, &terms, &ledger, &HashMap::new(), 1_001)
            .await
            .unwrap();
        assert_eq!(gone.counted.lifetime().as_str(), "70");
        rail.forget_history(&id);
        assert!(read_usage(&rail, payer, &terms, &ledger, &claims, 1_001)
            .await
            .is_none());
        assert_eq!(rail.executions(&id), 1);
    }
}
