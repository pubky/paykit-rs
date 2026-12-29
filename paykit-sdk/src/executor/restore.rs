//! Check the ordinary direct successor of the backed-up executor ledger (Paykit spec 8.3).

use std::collections::{HashMap, HashSet};

use paykit_lib::allowances::{
    check_successor, usage, AllowanceTerms, ClaimState, CompactedFailed, EntryOutcome, Ledger,
    LedgerEntry, Usage,
};
use paykit_lib::records::{ActivityRecord, RecordBinding, StoredMessage};
use paykit_lib::{AllowanceId, Asset, Body, EndpointAmount, PaymentAmount};
use pubky_dispatch_client::app::{
    Alarm, KeptOp, KeptReason, RecordRead, RecordTarget, SharedRecord,
};
use pubky_dispatch_core::ops::{Condition, RecordVersion};
use pubky_dispatch_core::shared::ApplicationRef;

use super::approval::ApprovedOpening;
use super::believed::{believed_ledger, Doubt};
use super::checkpoint::{ledger_target, needs_resume_confirmation, ExecutorCheckpoint};
use super::compaction::{CompactionRead, LedgerCompaction, Retired};
use super::evidence::{AppliedRecord, Purpose};
use super::outcomes::PayerHistory;
use super::ExecutorHistory;
use super::{reconciled_usage, Accounting};
use crate::allowances::allowance_target;
use crate::state::key;
use crate::{Paykit, Result};

const MISSING_LEDGER: &str =
    "the current service is missing the executor's accepted permanent ledger";
const EARLIER_LEDGER: &str = "the ledger write is based before the executor's accepted version";
const MISSING_PAYMENT: &str =
    "the service ledger omits a paid Allowance attempt opened after the accepted write";

/// The SDK keeps the authenticated application it accepted. The spending batch must still
/// condition on both current records and atomically open the new attempt and reservation.
pub(super) struct ReconciledLedger {
    /// The evidence an outcome copied into the ledger may rest on, per attempt: narrower
    /// than what counts, so never count usage with it.
    pub(super) facts: HashMap<paykit_lib::AttemptId, paykit_lib::allowances::AttemptEvidence>,
    /// The attempts the ledger lists that this read's account inventory shows still pending
    /// at the payment method, whatever their claim or a lookup of them shows: their money
    /// may still move (Paykit spec 7.2, "a payment reported failed may still complete";
    /// 8.3, Pending holds a failure). Empty for a read without the inventory.
    pub(super) pending_at_method: Vec<paykit_lib::AttemptId>,
    /// The attempts the ledger lists whose claim this read shows `done` with nothing signed
    /// that verifies it: no sighting is kept of one ([`inventory_sighting`]), yet it counts
    /// spent, and its obligation is paid no more (Paykit spec 7.1, No new attempt once paid).
    /// Empty for a read that reads no claim.
    pub(super) shown_done: Vec<paykit_lib::AttemptId>,
    pub(super) signers: super::checkpoint::ReservationSigners,
    pub(super) applied_proposals: Vec<String>,
    /// The attempts the accepted ledger listed that this read, its verified successor, no
    /// longer lists, whichever installation's write dropped them: what this installation
    /// keeps of them changes in the commit that accepts the read
    /// ([`Paykit::ledger_dropped`]).
    pub(super) dropped: Vec<paykit_lib::AttemptId>,
    pub(super) ledger: Ledger,
    pub(super) usage: Usage,
    pub(super) evidence: KeptOp,
    pub(super) grant: Condition,
    pub(super) current: Condition,
    pub(super) terms: AllowanceTerms,
    pub(super) at: u64,
    pub(super) compaction: Option<LedgerCompaction>,
    pub(super) at_initial_ledger: bool,
    /// The obligations held from automatic payment: those of the attempts a confirmed resume
    /// counted spent for good, and of each attempt another installation of this App ID wrote
    /// after it that isn't `done` (Paykit spec 8.3, Resuming on confirmation; Doubtful
    /// obligations); and, under own lookups, of each attempt this installation's journal
    /// doesn't hold as its own that the method doesn't know (Own lookups outside a restore).
    pub(super) resume_held: std::collections::HashSet<[u8; 32]>,
    /// This read reconciled a restored executor's ledger in full: the wallet's complete
    /// history answered and the ledger's continuation from its checkpoint verified (Paykit
    /// spec 8.3, Resuming the same executor;
    /// [`super::checkpoint::ExecutorCheckpoint::same_executor`]).
    pub(super) same_executor: bool,
    /// What a trial read verified and, keeping nothing, left unkept: the strong sightings a
    /// recording read would have kept ([`Paykit::saw_paid`]), by attempt, and the attempts
    /// the complete history listed ([`Paykit::keep_history_listed`]). A resume confirmation
    /// keeps them in the commit that keeps the checkpoint the trial read. Empty for a
    /// recording read.
    pub(super) unkept: UnkeptReads,
}

/// What a trial read kept nothing of ([`ReconciledLedger::unkept`]).
#[derive(Clone, Debug, Default)]
pub(crate) struct UnkeptReads {
    pub(super) sightings: HashMap<paykit_lib::AttemptId, crate::pay::KeptSighting>,
    /// The attempts the complete history listed, each with its claim and whether the
    /// history showed it running.
    pub(super) listed: Vec<(paykit_lib::AttemptId, [u8; 32], bool)>,
}

fn compacted_transfer_matches(
    obligation: [u8; 32],
    amount: &PaymentAmount,
    retired: Option<&LedgerEntry>,
    failed: Option<&CompactedFailed>,
    grant_asset: &Asset,
) -> bool {
    let saved = match (retired, failed) {
        (Some(entry), None) => (entry.obligation, &entry.asset, &entry.value),
        (None, Some(entry)) => (entry.obligation, grant_asset, &entry.value),
        _ => return false,
    };
    saved == (obligation, &amount.asset, &amount.value)
}

/// How the claim of an attempt the ledger holds reads for counting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ClaimClass {
    /// A state verified against a signed opening: a failure gives way to a later signed
    /// `done` (Paykit spec 8.3, `failed` releases).
    Verified(super::ReservationClaim),
    /// No opening verifies it: what the read, or a signed `done` held without its opening,
    /// shows.
    Shown(super::ClaimShows),
}

/// [`ClaimClass`] of `attempt` on `obligation`, from its claim `read` (none when the claim is
/// gone), the signed `openings` that bind it, each with its sequence, and `verifies`, which
/// says whether this app holds a signed outcome for a state after an opening's sequence. A
/// read can lag behind the claim, so a later signed `done` wins over a failure it shows, and
/// a signed `done` counts even without its opening.
fn classify_claim(
    read: Option<&pubky_dispatch_client::app::ClaimRead>,
    attempt: paykit_lib::AttemptId,
    obligation: [u8; 32],
    openings: &[(super::ReservationClaim, u64)],
    verifies: impl Fn(super::ReservationClaim, u64) -> bool,
) -> ClaimClass {
    for &(claim, opened) in openings {
        if let Some(state) = super::evidence::settled_state(claim, |state| verifies(state, opened))
        {
            return ClaimClass::Verified(state);
        }
    }
    let signed_done = verifies(
        super::ReservationClaim {
            obligation,
            state: ClaimState::Done,
        },
        0,
    );
    ClaimClass::Shown(match read {
        Some(read) => unverified_claim(read, attempt, signed_done),
        None if signed_done => super::ClaimShows::SignedDone,
        None => super::ClaimShows::Gone,
    })
}

/// What the read keeps of what an unverified claim shows for an attempt a confirmed resume
/// counted spent. It counts spent whatever the claim shows, so only a signed `done` adds
/// anything: it is checked evidence whether or not its opening is at hand, and it stays the
/// payment seen made and the outcome to copy into the ledger. A `done` only the read shows,
/// or a claim that is gone, adds nothing to what was counted (Paykit spec 7.1, No new
/// attempt once paid; 8.3, Resuming on confirmation).
fn counted_shown(shown: super::ClaimShows) -> Option<super::ClaimShows> {
    (shown == super::ClaimShows::SignedDone).then_some(shown)
}

/// Each attempt the ledger lists, an entry or a compacted failure, with its obligation.
pub(super) fn ledger_attempts(ledger: &Ledger) -> Vec<(paykit_lib::AttemptId, [u8; 32])> {
    ledger
        .entries
        .iter()
        .map(|entry| (entry.attempt_id, entry.obligation))
        .chain(
            ledger
                .failed
                .iter()
                .map(|item| (item.attempt_id, item.obligation)),
        )
        .collect()
}

/// The attempts of `ledger` whose sighting a read asks for, with their obligations: every
/// compacted failure, and each entry `asks` picks.
fn asked_attempts(
    ledger: &Ledger,
    asks: impl Fn(&LedgerEntry) -> bool,
) -> Vec<(paykit_lib::AttemptId, [u8; 32])> {
    ledger
        .entries
        .iter()
        .filter(|entry| asks(entry))
        .map(|entry| (entry.attempt_id, entry.obligation))
        .chain(
            ledger
                .failed
                .iter()
                .map(|item| (item.attempt_id, item.obligation)),
        )
        .collect()
}

/// Whether a read with no claim read and no method history asks for `entry`'s sighting:
/// only where the entry holds `failed`. There a sighting is the only paid evidence, and it
/// changes only how a failure counts: an entry with no outcome and no claim read counts
/// spent, and a `done` one counts spent, whatever was seen (Paykit spec 8.3, `failed`
/// releases).
fn asks_without_reads(entry: &LedgerEntry) -> bool {
    entry.outcome == Some(EntryOutcome::Failed)
}

/// Whether a read with the claim reads and the method's history asks for `entry`'s
/// sighting, given the claim state it verified (`claim`) and whether the history lists the
/// attempt (`in_history`). Every entry without a `done` outcome is asked: one with no
/// outcome can still read failed or open, and a sighting then counts it spent. A `done`
/// entry counts spent and copies nothing whatever was seen, so it is asked only where the
/// history lists it and no `done` claim is verified: the history pass accepts such a
/// payment only once something shows it paid, and a sighting can be what shows it (Paykit
/// spec 8.3, `failed` releases).
fn asks_after_reads(entry: &LedgerEntry, claim: Option<ClaimState>, in_history: bool) -> bool {
    match (entry.outcome, claim) {
        (Some(EntryOutcome::Done), Some(ClaimState::Done)) => false,
        (Some(EntryOutcome::Done), None) => in_history,
        _ => true,
    }
}

/// Whether a read with the method's history leaves `entry`'s claim, and its payer record,
/// unread: only where the entry holds `done`, the history lists the attempt (`in_history`),
/// every entry was reconciled since the last restore (`read_in_full`,
/// [`super::checkpoint::ExecutorCheckpoint::read_in_full`]), and this installation already keeps a
/// sighting of the entry's obligation (`seen`) from a source independent of the method's
/// own proof ([`crate::journal::PaidSource::standing`]). The count of a `done` entry
/// doesn't depend on its claim (Paykit spec 8.3, Outcomes in the ledger), and Paykit spec
/// 14 lists no read of each earlier payment's claim before money moves, so the claim is
/// read once, on the first read with the method's history after the payment went through
/// (a payment, an automatic acceptance or a reconciliation), which keeps the sighting, and
/// not on every later one.
///
/// Auditing assumption: such a sighting was kept by an earlier read from a verified signed
/// `done`, a payer proof on a dated write of the payer record or the method's paid history,
/// never from a claim read alone. A settled tombstone keeps only the standing of the
/// method's proof until the payer record corroborates it (Paykit spec 8.3). A `done` entry
/// counts spent whatever is seen, so the entry counts as sighted, as where its claim is
/// gone: skipping its read can lift a hold a rebuilt or divergent view of the claim would
/// raise, never lower the usage counted. A restored executor reconciles every entry against
/// its claim (Paykit spec 8.3, Resuming the same executor), so it skips none, whether or not
/// its user confirmed a resume, until one such read ended well; from then on it reads the
/// ledger as one never restored, until another restore or a read that ends its continuation.
fn skips_claim_read(
    entry: &LedgerEntry,
    in_history: bool,
    read_in_full: bool,
    seen: Option<&crate::journal::PaidSeen>,
) -> bool {
    entry.outcome == Some(EntryOutcome::Done)
        && in_history
        && read_in_full
        && seen
            .is_some_and(|seen| seen.obligation == entry.obligation && seen.source.standing() >= 2)
}

impl Paykit {
    /// Whether to keep the sighting of the payment `source` shows made of the ledger's attempt
    /// `id` of `obligation`, and the deadline it is named paid by, which the claim and the
    /// journal give ([`crate::state::named_deadline`]); the caller keeps it
    /// ([`Paykit::saw_paid`]). An attempt already seen this way, by `held` (the sighting read
    /// before, if any) or the store, reads nothing more, unless `again`. Every
    /// sighting is written with its name, in one commit, and a restore keeps a name either
    /// copy holds. A sighting stands without its name only once the name was pruned, from its
    /// deadline plus 30 days, while a journal entry or the Allowance ledger keeps the facts,
    /// as a backup can carry them: past that time the obligation can't be paid, and naming it
    /// again from a claim that is gone would keep the key for good. A claim the read hasn't
    /// read yet is read once for its deadline and kept in `reads`. Returns the deadline the
    /// sighting names, or `None` where there is nothing to keep (Paykit spec 7.1, No new
    /// attempt once paid). It writes no sighting.
    async fn sighting_to_keep(
        &mut self,
        id: &paykit_lib::AttemptId,
        obligation: [u8; 32],
        source: crate::journal::PaidSource,
        held: Option<Option<crate::journal::PaidSeen>>,
        again: bool,
        reads: &mut ClaimReads,
    ) -> Result<Option<Option<u64>>> {
        let seen = match held {
            Some(seen) => seen,
            None => self.held_sighting(id, obligation).await?,
        };
        if !again && seen.is_some_and(|seen| seen.source.standing() >= source.standing()) {
            return Ok(None);
        }
        let counted = reads.counts(id);
        let read = reads.read(self, &obligation, counted).await?;
        let lists = read
            .as_ref()
            .is_some_and(|read| read.view.attempt(&id.to_bytes()).is_some());
        let own = self
            .journal_entry_on(id, &obligation)
            .await?
            .map(|entry| entry.deadline);
        let claim = read.as_ref().and_then(|read| read.view.deadline);
        Ok(Some(crate::state::named_deadline(lists, claim, own)))
    }

    /// The attempts `ledger` lists that this installation ever saw paid by a strong source,
    /// for the obligation the ledger holds ([`Paykit::paid_seen`]), of those the read asks for
    /// ([`asked_attempts`]): only where a sighting can change what the read counts or
    /// writes, so a ledger of payments that went through costs no store read here. A
    /// corrupt facts record of an attempt asked for fails the read; one of an attempt not
    /// asked for isn't read, so it doesn't fail it.
    async fn sighted_of(
        &self,
        ledger: &Ledger,
        asks: impl Fn(&LedgerEntry) -> bool,
    ) -> Result<std::collections::HashSet<paykit_lib::AttemptId>> {
        let attempts = asked_attempts(ledger, asks);
        let ids: Vec<_> = attempts.iter().map(|(id, _)| *id).collect();
        let seen = self.paid_seen_of(&ids).await?;
        Ok(attempts
            .into_iter()
            .filter(|(id, obligation)| {
                seen.get(id)
                    .is_some_and(|sighting| sighting.obligation == *obligation)
            })
            .map(|(id, _)| id)
            .collect())
    }
}

/// What a claim read shows of `attempt` when no signed opening verifies it: a `done` it shows,
/// or a signed `done` held without its opening (`signed_done`), which counts the attempt
/// spent; anything else leaves the failure the ledger holds as it is (Paykit spec 8.3,
/// `failed` releases).
fn unverified_claim(
    read: &pubky_dispatch_client::app::ClaimRead,
    attempt: paykit_lib::AttemptId,
    signed_done: bool,
) -> super::ClaimShows {
    use pubky_dispatch_core::claims::Outcome;
    let shown = read
        .view
        .attempt(&attempt.to_bytes())
        .map(|shown| shown.outcome);
    match (signed_done, shown) {
        (true, _) => super::ClaimShows::SignedDone,
        (false, Some(Outcome::Done)) => super::ClaimShows::ShownDone,
        (false, Some(Outcome::Open | Outcome::Unknown | Outcome::Failed) | None) => {
            super::ClaimShows::Gone
        }
    }
}

/// The ledger the service shows judged against the version this executor kept (Paykit spec
/// 8.3, Last ledger version; Paykit wire 5.5): the reason of the rollback alarm it raises, or
/// none. `shown` is the current write's application and the version it was built on, `None`
/// where the service confirms the ledger absent; `kept` is the kept write's application. A
/// confirmed absence, or a write other than the kept one built before it, means the service
/// lost writes this executor accepted. Every read that compares the two takes this one
/// judgement: the payment read ([`Paykit::restore_executor_ledger`]), the resume read and
/// the amounts a view shows ([`believed_ledger`]).
pub(super) fn ledger_behind_kept(
    shown: Option<(ApplicationRef, RecordVersion)>,
    kept: ApplicationRef,
) -> Option<&'static str> {
    let kept_version = RecordVersion {
        generation: kept.generation,
        version: kept.seq,
    };
    match shown {
        None => Some(MISSING_LEDGER),
        Some((revision, expected)) if revision != kept && expected < kept_version => {
            Some(EARLIER_LEDGER)
        }
        Some(_) => None,
    }
}

impl Paykit {
    /// Raise the rollback alarm [`ledger_behind_kept`] names, and return it as the read's
    /// error: the alarm stops every write of the wallet until the signer resolves it.
    pub(super) async fn ledger_rollback(&mut self, reason: &str) -> crate::PaykitError {
        match self
            .app
            .raise_rollback(crate::protocol::BACKUP_NAME, reason)
            .await
        {
            Ok(alarm) => pubky_dispatch_client::app::AppError::Alarm(alarm).into(),
            Err(error) => error.into(),
        }
    }

    /// A claim read for the restore read: `Some` with what the claim shows, or `None` where the
    /// claim couldn't be reached. Only a read for attempts a confirmed resume all counted spent
    /// (`counted`) tolerates an unreachable Dispatch service: what the confirmation counted spends
    /// whatever the claim shows, so it never holds the read (Paykit spec 8.3, Resuming on
    /// confirmation). That is no completed read: an attempt the confirmation didn't count needs
    /// its claim read even where another attempt of the same obligation was counted. Every other
    /// failure is the read's.
    pub(super) async fn claim_read_counted(
        &mut self,
        obligation: &[u8; 32],
        counted: bool,
    ) -> Result<Option<Option<pubky_dispatch_client::app::ClaimRead>>> {
        match self.read_claim(obligation).await {
            Err(crate::PaykitError::Client(error))
                if counted
                    && matches!(
                        error.unkept(),
                        pubky_dispatch_client::app::AppError::Transport(_)
                    ) =>
            {
                Ok(None)
            }
            read => Ok(Some(read?)),
        }
    }
}

/// The restore read's claim reads, by obligation, the obligations whose claim couldn't be
/// reached for attempts a confirmation counted ([`Paykit::claim_read_counted`]), and those attempts.
struct ClaimReads {
    reads: HashMap<[u8; 32], Option<pubky_dispatch_client::app::ClaimRead>>,
    unreached: HashSet<[u8; 32]>,
    counted: HashSet<paykit_lib::AttemptId>,
}

impl ClaimReads {
    fn new(counted: HashSet<paykit_lib::AttemptId>) -> Self {
        Self {
            reads: HashMap::new(),
            unreached: HashSet::new(),
            counted,
        }
    }

    /// Whether a confirmed resume counted the attempt `id` spent.
    fn counts(&self, id: &paykit_lib::AttemptId) -> bool {
        self.counted.contains(id)
    }

    /// What the claim of `obligation` shows, read once for attempts that are all `counted`,
    /// and read again for any attempt that isn't where the earlier read didn't reach it.
    async fn read(
        &mut self,
        wallet: &mut Paykit,
        obligation: &[u8; 32],
        counted: bool,
    ) -> Result<Option<pubky_dispatch_client::app::ClaimRead>> {
        if let Some(read) = self.reads.get(obligation) {
            if counted || !self.unreached.contains(obligation) {
                return Ok(read.clone());
            }
        }
        let read = wallet.claim_read_counted(obligation, counted).await?;
        self.unreached.remove(obligation);
        let read = read.unwrap_or_else(|| {
            self.unreached.insert(*obligation);
            None
        });
        self.reads.insert(*obligation, read.clone());
        Ok(read)
    }

    /// Keeps `read`, a completed read of the claim of `obligation`.
    fn keep(&mut self, obligation: [u8; 32], read: Option<pubky_dispatch_client::app::ClaimRead>) {
        self.unreached.remove(&obligation);
        self.reads.insert(obligation, read);
    }

    /// The read held for `obligation`, if any.
    fn held(&self, obligation: &[u8; 32]) -> Option<&pubky_dispatch_client::app::ClaimRead> {
        self.reads.get(obligation).and_then(Option::as_ref)
    }
}

/// Whether the payments of an Allowance that a complete history lists and that no ledger
/// entry or compaction receipt here accounts for, by their scaled amounts, are the compacted
/// payments a confirmed resume's totals stand for (`confirmed`: the count and the scaled
/// amount): only if they add up to those totals exactly, in number and in amount (Paykit spec
/// 8.3, Resuming on confirmation; Paykit wire 5.5). An overflow matches nothing.
fn confirmed_compaction_matches(unaccounted: &[u128], confirmed: Option<(u64, u128)>) -> bool {
    let Some((count, spent)) = confirmed else {
        return false;
    };
    let total = unaccounted
        .iter()
        .try_fold(0u128, |total, amount| total.checked_add(*amount));
    u64::try_from(unaccounted.len()).ok() == Some(count) && total == Some(spent)
}

/// What a read on the wallet's complete history establishes for a restored executor that
/// holds no confirmation ([`Paykit::executor_base_on_history`]), named so a resume offer
/// decides on the reason and never on a missing base alone.
pub(super) enum HistoryBase {
    /// The ledger's continuation verifies and usage is known: Resuming the same executor
    /// holds, and no confirmation is needed.
    Verified,
    /// The ledger moved past the version the backup kept in a way the read can't follow
    /// step by step ([`restored_behind`]): its user's confirmation takes it on.
    Behind,
    /// Usage can't be established: the history and the ledger don't reconcile, a preparation
    /// is left unmatched, or a payer record can't be read now. A confirmation would leave usage
    /// unknown.
    NotEstablished,
}

/// Why a read of the executor's ledger fails. The two are told apart because only a caller
/// that needs the base waits for a record not shown now ([`no_base_as_none`]).
pub(super) enum LedgerError {
    /// The read of the Allowance or of its ledger says nothing of the record now: it is made
    /// again later ([`crate::requests::unread`]).
    Unread(crate::PaykitError),
    /// Every other failure, a stop of the whole wallet among them.
    Failed(crate::PaykitError),
}

impl<E: Into<crate::PaykitError>> From<E> for LedgerError {
    fn from(error: E) -> Self {
        Self::Failed(error.into())
    }
}

impl LedgerError {
    /// The error as a caller that needs the base returns it.
    pub(super) fn into_error(self) -> crate::PaykitError {
        match self {
            Self::Unread(error) | Self::Failed(error) => error,
        }
    }

    /// Whether the executor is restored and not resumed since, such as behind its own ledger.
    fn not_resumed(&self) -> bool {
        matches!(self, Self::Failed(error) if error.refusal()
        == Some(&crate::Refusal::HeldForUser(
            crate::HeldForUserReason::AllowanceNotResumedAfterRestore,
        )))
    }
}

/// What a read of the ledger ([`Paykit::restore_executor_ledger`]) establishes.
type LedgerBase = std::result::Result<Option<ReconciledLedger>, LedgerError>;

/// What `read`, which doesn't show the Allowance or its ledger now, leaves of the base: none
/// where the Dispatch shows no record, or a write this app doesn't take, which contradicts what
/// this executor accepted; else the error of a read that says nothing now.
fn not_shown(read: &RecordRead) -> LedgerBase {
    match crate::requests::unread_record(read) {
        None => Ok(None),
        Some(stop) if crate::pay::stops_resume(&stop) => Err(LedgerError::Failed(stop)),
        Some(unread) => Err(LedgerError::Unread(unread)),
    }
}

/// `read` for a caller that goes on without the ledger: no base also for an executor restored
/// behind its own ledger, and for a record not shown now.
fn no_base_as_none(read: LedgerBase) -> Result<Option<ReconciledLedger>> {
    match read {
        Err(error) if error.not_resumed() => Ok(None),
        Err(LedgerError::Unread(_)) => Ok(None),
        other => other.map_err(LedgerError::into_error),
    }
}

/// Whether a restored executor's checkpoint is behind its own ledger: the current write,
/// this executor's own under its grant (`own`), is built on a version after the one the
/// backup accepted, or the one a resume kept, so a write between them is missing. Once a
/// later write supersedes it, that write reads only as a stub, so no later read brings back
/// what it held, and this version makes no repair (Paykit spec 8.3, "Resuming the same
/// executor": "If it cannot establish the current complete ledger, automatic payment waits
/// for the missing evidence, a valid handoff or a complete-authority repair"). Its user's
/// confirmed resume takes it on (Paykit spec 8.3, Resuming on confirmation). A write built on
/// the accepted version itself is a single step the restore checks as usual; one this
/// installation wasn't restored into is never behind this way.
pub(super) fn restored_behind(
    restored: bool,
    current: &AppliedRecord,
    accepted: &AppliedRecord,
    own: impl Fn(&pubky_dispatch_core::ops::OpBody) -> bool,
) -> bool {
    restored
        && !current.follows(accepted)
        && own(current.op.body())
        && current.pins_write_after(accepted)
}

/// A settled tombstone can outlive its signed opening. It corroborates a Done entry
/// already accepted under this grant, never a new reservation (Paykit spec 8.3).
/// The caller must also verify the dated payer proof and the method's exact transfer.
fn settled_after_accepted_payment(
    read: &pubky_dispatch_client::app::ClaimRead,
    previous: Option<&LedgerEntry>,
    accepted_at: u64,
    entry: &LedgerEntry,
    executor: [u8; 16],
) -> bool {
    use paykit_lib::allowances::EntryOutcome;
    use pubky_dispatch_core::claims::{ClaimStatus, Outcome};

    let claim = &read.view;
    claim.tombstone
        && read.entries.is_empty()
        && claim.status == ClaimStatus::Settled
        && !claim.rebuilt
        && !claim.divergent
        && claim.claim_key == entry.obligation
        && entry.outcome == Some(EntryOutcome::Done)
        && previous == Some(entry)
        && claim
            .attempt(&entry.attempt_id.to_bytes())
            .is_some_and(|attempt| {
                attempt.owner == executor
                    && attempt.outcome == Outcome::Done
                    && attempt.resolved_by == Some(executor)
                    && !attempt.duplicate
                    && !attempt.possibly_duplicate
                    && entry.at <= attempt.opened_at
                    && attempt.opened_at <= accepted_at
            })
}

/// The original request and payer proof agree on the destination and any Billing Period.
/// Establish this before amount or Allowance attribution (Paykit wire 4.5, 4.9-4.10).
struct RequestedPayment<'a> {
    request: &'a StoredMessage,
    body: &'a paykit_lib::bodies::PaymentRequest,
    proof: &'a StoredMessage,
    paid: &'a paykit_lib::bodies::PaymentProof,
    detail_rates: Option<&'a [paykit_lib::Rate]>,
}

impl<'a> RequestedPayment<'a> {
    fn bind(
        activity: &'a ActivityRecord,
        request: &'a StoredMessage,
        proof: &'a StoredMessage,
        occurrence: Option<paykit_lib::periods::PeriodRef>,
    ) -> Option<Self> {
        use paykit_lib::bodies::RequestDestination;

        let Body::PaymentRequest(body) = request.body() else {
            return None;
        };
        let Body::PaymentProof(paid) = proof.body() else {
            return None;
        };
        let period = paid
            .check_against(body)
            .ok()?
            .map(paykit_lib::periods::PeriodRef::from);
        let request_hash = request.hash();
        let endpoint = &paid.payment_endpoint_identifier;
        if period != occurrence
            || proof.message().refs.first() != Some(&request_hash)
            || !crate::periods::destination_app_permitted(body, paid.payment_app_id)
            || body
                .accepted_payment_endpoint_identifiers
                .as_ref()
                .is_some_and(|ids| !ids.contains(endpoint))
        {
            return None;
        }
        let later = match period {
            Some(period) => crate::periods::needs_period_destination(body, period).ok()?,
            None => false,
        };
        let selected = match proof.message().refs.as_slice() {
            [_] if !later => None,
            [_, hash] if period.is_some() => {
                let selected = activity.period_details.as_ref()?;
                let Body::PaymentPeriodDetails(details) = selected.body() else {
                    return None;
                };
                if selected.hash() != *hash
                    || selected.message().refs != [request_hash]
                    || selected.sender() != request.sender()
                    || selected.check_payee_sender(body).is_err()
                    || details.check_against(body).is_err()
                    || Some(details.billing_period) != period
                {
                    return None;
                }
                if later {
                    if paid.list_version.is_some()
                        || selected.cert().app_id() != paid.payment_app_id
                        || !details.payment_endpoints.as_ref()?.contains_key(endpoint)
                    {
                        return None;
                    }
                } else if details.rates.is_none() {
                    return None;
                }
                Some(details)
            }
            _ => return None,
        };
        if let (false, RequestDestination::Endpoints(endpoints)) = (later, &body.destination) {
            if paid.list_version.is_some()
                || request.cert().app_id() != paid.payment_app_id
                || !endpoints.contains_key(endpoint)
            {
                return None;
            }
        }
        Some(Self {
            request,
            body,
            proof,
            paid,
            detail_rates: selected.and_then(|d| d.rates.as_deref()),
        })
    }

    /// The request's amount, where the proof's endpoint is paid just that: `None` where a
    /// rate prices the endpoint, or its asset isn't the request's.
    fn requested_amount(&self) -> Option<&'a PaymentAmount> {
        if !self.body.is_recurring() && self.body.conversion.is_none() {
            return Some(&self.body.amount);
        }
        let endpoint = &self.paid.payment_endpoint_identifier;
        let rates = self
            .detail_rates
            .or_else(|| crate::conversion::fixed_rates(self.body.conversion.as_ref()));
        (endpoint.asset_segment() == Some(self.body.amount.asset.as_str())
            && rates.is_none_or(|rates| {
                matches!(paykit_lib::rate_for_endpoint(rates, endpoint), Ok(None))
            }))
        .then_some(&self.body.amount)
    }

    /// A seller receipt can establish an expired journal's fixed or plain transfer
    /// when every allowed endpoint precision produces the wallet's exact amount.
    fn receipted_amount(&self, activity: &ActivityRecord, transfer: &PaymentAmount) -> bool {
        if !self.body.is_recurring() || self.detail_rates.is_some() {
            return false;
        }
        let Some(receipt) = crate::receipts::displayed_receipt(activity, Some(self.body)) else {
            return false;
        };
        if receipt.message().refs != [self.proof.hash(), self.request.hash()] {
            return false;
        }
        let rates = crate::conversion::fixed_rates(self.body.conversion.as_ref());
        let price = |digits| {
            matches!(paykit_lib::amount_for_endpoint(&self.body.amount, rates,
                &self.paid.payment_endpoint_identifier, digits), Ok(EndpointAmount::ByRate{amount,..}
                | EndpointAmount::RequestedAsset(amount)) if &amount == transfer)
        };
        price(0) && price(paykit_lib::amount::MAX_FRACTION_DIGITS as u32)
    }
}

/// How this executor established the application it is about to incorporate.
#[derive(Clone, Copy)]
pub(super) enum LedgerRead {
    Inventory,
    /// The base an attempt's outcome is written on. `held`: first the copies held, which the
    /// outcome's batch names as its exact conditions; otherwise both records read now.
    Outcome {
        held: bool,
    },
    /// The write this app's own batch applied, at the version the batch's answer gave it.
    Applied(ApplicationRef),
}

/// Where a read of the ledger takes the Allowance, the ledger and the claim from, and whether
/// it keeps what it sees.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ReadFrom<'a> {
    /// The copies this app holds, with no request. They only ever establish a base: the
    /// accepted ledger, or the write this app's own batch made, whose answer proved it with
    /// the claim beside it. Whatever they don't establish answers `None`, never a refusal or
    /// an alarm, and the service is read.
    Held,
    /// The service.
    Service,
    /// The service, for the checkpoint a resume confirmation would keep, beside the
    /// preparations that confirmation deletes, taken as deleted
    /// ([`Paykit::prepared_ledger`]): it judges by the rules of every read and keeps nothing of
    /// what it judges, only the mark of a claim it reads SETTLED ([`Paykit::read_claim`]).
    Trial(&'a [String]),
}

#[derive(Clone, Copy)]
pub(super) enum LedgerChange<'a> {
    Reservation(&'a LedgerEntry),
    Outcome(&'a LedgerEntry),
}

/// Rebuild the complete executor write before accepting its accompanying claim.
pub(super) fn ledger_change<'a>(
    held: &Ledger,
    current: &'a Ledger,
    terms: &AllowanceTerms,
) -> Result<Option<LedgerChange<'a>>> {
    if let Some(entry) = current.entries.last().filter(|entry| {
        entry.outcome.is_none()
            && !held
                .entries
                .iter()
                .any(|e| e.attempt_id == entry.attempt_id)
            && !held.failed.iter().any(|e| e.attempt_id == entry.attempt_id)
    }) {
        let expected = super::ledger::reserved_ledger(terms, held.clone(), entry.clone())?;
        // A removed entry takes its unknown members with it on the wire (Paykit wire 5).
        return Ok(
            (expected.to_json()? == current.to_json()?).then_some(LedgerChange::Reservation(entry))
        );
    }
    let mut expected = held.clone();
    for (previous, entry) in expected.entries.iter_mut().zip(&current.entries) {
        if previous.outcome != entry.outcome {
            previous.outcome = entry.outcome;
            return Ok((expected == *current).then_some(LedgerChange::Outcome(entry)));
        }
    }
    Ok(None)
}

impl Paykit {
    /// The Dispatch alarm that stopped this wallet after an Allowance ledger rollback
    /// (Paykit spec 8.3, Dispatch spec 10.1). Show that payments are paused and why. The
    /// alarm survives reopening the wallet, and ends in the receive that follows the later
    /// generation the signer declares a provider loss with, or moves the identity to
    /// (`AppEvent::AlarmEnded`).
    pub fn ledger_alarm(&self) -> Option<Alarm> {
        self.app
            .alarm()
            .filter(|alarm| {
                matches!(alarm, Alarm::ProtocolRollback { protocol, reason }
                if protocol == crate::protocol::BACKUP_NAME
                    && matches!(reason.as_str(), MISSING_LEDGER | EARLIER_LEDGER | MISSING_PAYMENT))
            })
            .cloned()
    }

    /// Reconcile this app's accepted Allowance ledger (Paykit spec 8.3). Returns the verified
    /// usage, counting outstanding reservations in full. When the wallet gives no complete
    /// account history, an executor never restored, or one whose user confirmed a resume
    /// since its last restore, that has held every grant of the Allowance counts from its own
    /// method's lookups (Own lookups outside a restore, Resuming on confirmation); when it
    /// can't, or the current signed grant, ledger and claim cannot be reconciled with its
    /// checkpoint, automatic use remains held.
    ///
    /// # Errors
    ///
    /// [`crate::HeldForUserReason::AllowanceNotResumedAfterRestore`] for an executor restored
    /// without a complete history, or after a provider loss, until its user confirms a resume
    /// ([`Paykit::allowance_resume`]), or restored behind its own ledger.
    /// [`crate::Refusal::DispatchUnavailable`], or the Dispatch's own answer, while the
    /// Allowance or its ledger can't be read for now: the same call later. The stored or
    /// signed evidence cannot be read, the client raises a rollback alarm, or the service or
    /// storage operation fails. A successful reconciliation durably accepts the complete
    /// current ledger before reporting its usage. [`crate::Refusal::AppRemoved`] in a removed
    /// app.
    pub async fn reconcile_allowance(&mut self, record: &[u8; 32]) -> Result<Option<Usage>> {
        self.refuse_removed()?;
        // A delivery operation for the whole call (Paykit spec 8.1).
        let _delivery = self.delivery_operation();
        Ok(Box::pin(self.paying_base(record, LedgerRead::Inventory))
            .await?
            .map(|checked| checked.usage))
    }

    /// The executor's base for deciding a payment: as [`Self::executor_base`], but an
    /// executor restored behind its own ledger refuses with
    /// [`crate::HeldForUserReason::AllowanceNotResumedAfterRestore`] instead of reading as
    /// no base, so the user is told the ways forward, and a read of the Allowance or its ledger
    /// that says nothing of it now is an error to try again later, not a hold for the user.
    pub(super) async fn paying_base(
        &mut self,
        record: &[u8; 32],
        source_kind: LedgerRead,
    ) -> Result<Option<ReconciledLedger>> {
        let local = key::executor_checkpoint(record);
        let Some(history) = self.local_get::<ExecutorHistory>(&local).await? else {
            return Ok(None);
        };
        Box::pin(self.executor_ledger(record, source_kind, history, None))
            .await
            .map_err(LedgerError::into_error)
    }

    /// What a full read on the wallet's complete history the caller already read,
    /// `complete`, establishes for a restored executor that holds no confirmation: the read
    /// asks the method for nothing more, so one history read decides (Paykit spec 8.3,
    /// Resuming the same executor).
    pub(super) async fn executor_base_on_history(
        &mut self,
        record: &[u8; 32],
        complete: Vec<crate::rail::AllowanceHandoff>,
    ) -> Result<HistoryBase> {
        let local = key::executor_checkpoint(record);
        let Some(history) = self.local_get::<ExecutorHistory>(&local).await? else {
            return Ok(HistoryBase::NotEstablished);
        };
        let read =
            Box::pin(self.executor_ledger(record, LedgerRead::Inventory, history, Some(complete)))
                .await;
        match read {
            Ok(Some(_)) => Ok(HistoryBase::Verified),
            Ok(None) => Ok(HistoryBase::NotEstablished),
            // For a restored copy that holds no confirmation, read with a complete history,
            // this refusal comes only from the ledger having moved past the version kept
            // ([`restored_behind`]): the other refusals of this kind need a confirmation held
            // or no complete history.
            Err(error) if error.not_resumed() => Ok(HistoryBase::Behind),
            Err(error) => Err(error.into_error()),
        }
    }

    /// The executor's verified base for the Allowance at `record`, or none. An executor
    /// restored behind its own ledger reads as none here too, and so does an Allowance or a
    /// ledger that can't be read for now: writing an attempt's outcome, a reply or a payment's
    /// proof goes on without the ledger, as for any base it can't establish; only
    /// [`Self::paying_base`] refuses on them.
    pub(super) async fn executor_base(
        &mut self,
        record: &[u8; 32],
        source_kind: LedgerRead,
    ) -> Result<Option<ReconciledLedger>> {
        let local = key::executor_checkpoint(record);
        let Some(history) = self.local_get::<ExecutorHistory>(&local).await? else {
            return Ok(None);
        };
        Box::pin(self.executor_from_history(record, source_kind, history)).await
    }

    /// [`Self::executor_base`] from a history already read.
    pub(super) async fn executor_from_history(
        &mut self,
        record: &[u8; 32],
        source_kind: LedgerRead,
        history: ExecutorHistory,
    ) -> Result<Option<ReconciledLedger>> {
        no_base_as_none(Box::pin(self.executor_ledger(record, source_kind, history, None)).await)
    }

    async fn executor_ledger(
        &mut self,
        record: &[u8; 32],
        source_kind: LedgerRead,
        history: ExecutorHistory,
        complete: Option<Vec<crate::rail::AllowanceHandoff>>,
    ) -> LedgerBase {
        let Some(opening) = Box::pin(self.approved_opening(record)).await? else {
            return Ok(None);
        };
        let Some(source) = history.selected(&self.app, record, &opening) else {
            return Ok(None);
        };
        let mut checkpoint = Box::pin(self.finish_executor_grant(record, source, &opening)).await?;
        // Before any read of the ledger: the one accepted is of a service that is gone.
        if checkpoint.lost(&self.app) {
            return Err(super::not_resumed().into());
        }
        // Held copies stand for a read only in an app that followed this ledger up to now: a
        // restored one can hold copies older than its last use. Nor do they for an identity that
        // lost a provider: a conflicting upload leaves the version as it is, so only a read
        // shows it (Paykit spec 6, Divergent records).
        let mut read = Ok(None);
        if checkpoint.followed()
            && !self.lost_a_provider()
            && matches!(
                source_kind,
                LedgerRead::Applied(_) | LedgerRead::Outcome { held: true }
            )
        {
            read = Box::pin(self.restore_executor_ledger(
                record,
                &checkpoint,
                &opening,
                source_kind,
                None,
                ReadFrom::Held,
            ))
            .await;
        }
        if matches!(read, Ok(None)) {
            read = Box::pin(self.restore_executor_ledger(
                record,
                &checkpoint,
                &opening,
                source_kind,
                complete,
                ReadFrom::Service,
            ))
            .await;
        }
        let not_resumed = matches!(&read, Err(error) if error.not_resumed());
        let held_back = not_resumed || matches!(read, Ok(None));
        // Resuming the same executor, once kept, holds only while a read still verifies it,
        // and a resume confirmed since the restore only while a read doesn't refuse it for
        // being behind the ledger ([`Self::end_continuation`]). A read that says nothing of the
        // records now ends neither: the next one that does decides.
        if held_back {
            Box::pin(self.end_continuation(record, &history, not_resumed)).await?;
        }
        let Some(checked) = read? else {
            return Ok(None);
        };
        // Kept once, so the view can say no resume confirmation is needed.
        let newly_same_executor = checked.same_executor && !checkpoint.same_executor;
        checkpoint.same_executor |= checked.same_executor;
        if !checked.applied_proposals.is_empty()
            || history.0.len() > 1
            || newly_same_executor
            || !checked.dropped.is_empty()
            || (!checked.at_initial_ledger && checkpoint.later.as_ref() != Some(&checked.evidence))
        {
            Box::pin(self.keep_executor_checkpoint(record, &mut checkpoint, &checked)).await?;
        }
        Ok(Some(checked))
    }

    /// End, in its own commit, what lets the single copy `history` holds of the Allowance at
    /// `record` go on without a confirmation: Resuming the same executor kept by a read that
    /// verified it, and, where `behind`, a resume confirmed since the restore, which no longer
    /// continues once a read finds the ledger moved past what it can follow. The views then
    /// name a resume needed again (Paykit spec 8.3, Resuming the same executor; Resuming on
    /// confirmation). A kept flag is only ever on a single copy: every restore clears it.
    pub(super) async fn end_continuation(
        &mut self,
        record: &[u8; 32],
        history: &ExecutorHistory,
        behind: bool,
    ) -> Result<()> {
        let [kept] = history.0.as_slice() else {
            return Ok(());
        };
        let confirmed_behind = behind && kept.resumed.as_ref().is_some_and(|r| r.current);
        if !kept.same_executor && !confirmed_behind {
            return Ok(());
        }
        let mut cleared = kept.clone();
        cleared.same_executor = false;
        if confirmed_behind {
            if let Some(resumed) = cleared.resumed.as_mut() {
                resumed.current = false;
            }
        }
        let mut tx = crate::state::Tx::default();
        tx.put(
            &key::executor_checkpoint(record),
            &ExecutorHistory(vec![cleared]),
        )?;
        self.local_commit(tx).await
    }

    async fn keep_executor_checkpoint(
        &mut self,
        record: &[u8; 32],
        checkpoint: &mut ExecutorCheckpoint,
        checked: &ReconciledLedger,
    ) -> Result<()> {
        let mut tx = crate::state::Tx::default();
        for suffix in &checked.applied_proposals {
            tx.delete(&format!("{}{suffix}", key::LEDGER_PROPOSALS));
            tx.delete(&format!("{}{suffix}", key::LEDGER_BATCHES));
        }
        if let Some(receipt) = &checked.compaction {
            let Condition::RecordCurrent { key, .. } = checked.current else {
                return Err(crate::PaykitError::corrupt());
            };
            tx.put(&receipt.key(&key)?, receipt)?;
        }
        // Accepting the read and what this installation keeps of the attempts it no longer
        // lists go in one commit: a crash before it leaves both to the next read.
        for attempt in &checked.dropped {
            self.ledger_dropped(attempt, &mut tx).await?;
        }
        checkpoint.signers = checked.signers.clone();
        if !checked.at_initial_ledger {
            checkpoint.later = Some(checked.evidence.clone());
        }
        tx.put(
            &key::executor_checkpoint(record),
            &ExecutorHistory(vec![checkpoint.clone()]),
        )?;
        self.local_commit(tx).await
    }

    /// The Allowance and the ledger as this app holds them, with no request; `None` where it
    /// doesn't hold both, or the service reported one gone since.
    async fn held_base(
        &self,
        allowance: &RecordTarget,
        ledger: &RecordTarget,
    ) -> Result<Option<(SharedRecord, SharedRecord)>> {
        let allowance = self.app.record_key(allowance)?;
        let ledger = self.app.record_key(ledger)?;
        if self.record_gone(&allowance).await? || self.record_gone(&ledger).await? {
            return Ok(None);
        }
        Ok(self
            .app
            .shared_record(&allowance)
            .await?
            .zip(self.app.shared_record(&ledger).await?))
    }

    /// Read the ledger of the Allowance at `permanent_key` from `checkpoint`, as `from` says
    /// (Paykit spec 8.3).
    pub(super) async fn restore_executor_ledger(
        &mut self,
        permanent_key: &[u8; 32],
        checkpoint: &ExecutorCheckpoint,
        approval: &ApprovedOpening,
        source: LedgerRead,
        complete: Option<Vec<crate::rail::AllowanceHandoff>>,
        from: ReadFrom<'_>,
    ) -> LedgerBase {
        // A trial keeps no judgement: what it sees is what the read after the confirmation sees
        // and keeps, judged by the same rules ([`Paykit::resume_read`]).
        let (recording, resolved) = match from {
            ReadFrom::Trial(resolved) => (false, resolved),
            ReadFrom::Held | ReadFrom::Service => (true, Default::default()),
        };
        let held = from == ReadFrom::Held;
        let mut payer_history = PayerHistory::default();
        let Some(accepted) = checkpoint.accepted(&self.app, permanent_key, approval) else {
            return Ok(None);
        };
        let id = AllowanceId::parse(&checkpoint.allowance_id)?;
        // What every confirmed resume counted spent for good: an unreachable claim of one of
        // those attempts never holds the read, since what it counted spends whatever the claim
        // shows ([`Paykit::claim_read_counted`]).
        let spent_for_good = match &checkpoint.resumed {
            Some(resumed) => resumed.attempts().ok_or_else(crate::PaykitError::corrupt)?,
            None => Vec::new(),
        };
        // A claim read tolerates an unreachable service only for attempts counted here, never
        // for a later attempt of the same obligation ([`ClaimReads`]).
        let counted_attempts: std::collections::HashSet<paykit_lib::AttemptId> =
            spent_for_good.iter().map(|(id, _)| *id).collect();
        let allowance = allowance_target(&checkpoint.counterparty, &id);
        let ledger_target = ledger_target(&checkpoint.counterparty, &id);
        let ledger_key = self.app.record_key(&ledger_target)?;
        let (current_grant, current_ledger) = if held {
            let Some(base) = self.held_base(&allowance, &ledger_target).await? else {
                return Ok(None);
            };
            base
        } else {
            // Neither needs the other's answer. After a stop of the whole wallet, which either
            // can tell of, the Allowance's is judged first: what the ledger's shows counts only
            // beside the Allowance.
            let targets = [allowance.clone(), ledger_target.clone()];
            let (reads, _) = Box::pin(self.app.read_at_once(&targets, false)).await?;
            let Ok([grant, ledger]) = <[_; 2]>::try_from(reads) else {
                return Err(crate::PaykitError::corrupt().into());
            };
            let stop = [&grant, &ledger].into_iter().find_map(|read| {
                let told = match read {
                    Ok((read, _)) => crate::requests::unread_record(read),
                    Err(error) => Some(error.clone().into()),
                };
                told.filter(crate::pay::stops_resume)
            });
            if let Some(stop) = stop {
                return Err(LedgerError::Failed(stop));
            }
            let grant = match grant?.0 {
                RecordRead::Fresh(grant) => grant,
                read => return not_shown(&read),
            };
            let ledger = match ledger?.0 {
                RecordRead::Fresh(value) => value,
                RecordRead::Kept {
                    reason: KeptReason::NotFound,
                    ..
                } => {
                    let reason = ledger_behind_kept(None, accepted.application.revision)
                        .ok_or_else(crate::PaykitError::corrupt)?;
                    return Err(self.ledger_rollback(reason).await.into());
                }
                read => return not_shown(&read),
            };
            (grant, ledger)
        };
        let grant = self.app.kept_record_op(&current_grant.key).await?;
        let Some(grant) =
            grant.and_then(|op| AppliedRecord::current(&self.app, &allowance, &current_grant, &op))
        else {
            return Ok(None);
        };
        // An intervening grant, handoff, end or other Allowance change requires its own
        // authorization and accounting checks. This path covers the same grant throughout.
        if grant.revision != accepted.grant.revision {
            return Ok(None);
        }
        let Some(evidence) = &self.app.kept_record_op(&current_ledger.key).await? else {
            return Ok(None);
        };
        let Some(current) =
            AppliedRecord::current(&self.app, &ledger_target, &current_ledger, evidence)
        else {
            return Ok(None);
        };
        let mut claims = HashMap::new();
        let ledger = match believed_ledger(
            &self.app,
            &ledger_target,
            permanent_key,
            &accepted.record,
            &current,
            Some(accepted.application.revision),
        ) {
            Ok(ledger) => ledger,
            Err(_) if held => return Ok(None),
            Err(Doubt::Behind(reason)) => return Err(self.ledger_rollback(reason).await.into()),
            Err(Doubt::NotAccepted) => return Ok(None),
        };
        let Body::AllowanceProposal(proposed) = accepted.record.proposal.body() else {
            return Ok(None);
        };
        let exact_grant = Condition::RecordCurrent {
            key: *permanent_key,
            revision: grant.revision,
            deleted: false,
        };
        let Some(applied_proposals) = Box::pin(self.prepared_ledger(
            permanent_key,
            &accepted,
            &current,
            &exact_grant,
            resolved,
            !recording,
        ))
        .await?
        else {
            return Ok(None);
        };
        let mut signers = checkpoint.signers.clone();
        let mut compaction = None;
        let mut reads = ClaimReads::new(counted_attempts.clone());
        let mut unverified = HashMap::new();
        let mut recovered_copy = false;
        // Whether the claim of an outcome this write recorded shows something else since: the
        // full read below then counts it.
        let mut claim_moved = false;
        if current.revision != accepted.application.revision {
            if restored_behind(checkpoint.restored, &current, &accepted.application, |op| {
                op.app_id == Some(self.app_id()) && op.conditions.contains(&exact_grant)
            }) {
                if held {
                    return Ok(None);
                }
                return Err(crate::Refusal::HeldForUser(
                    crate::HeldForUserReason::AllowanceNotResumedAfterRestore,
                )
                .into());
            }
            if !current.follows(&accepted.application)
                || current.op.body().app_id != Some(self.app_id())
                || !current.op.body().conditions.contains(&exact_grant)
                || current.at_ms < accepted.application.at_ms
                || current.at_ms < grant.at_ms
                || check_successor(
                    &proposed.terms,
                    &accepted.ledger,
                    accepted.application.at_ms,
                    &ledger,
                    current.at_ms,
                )
                .is_err()
            {
                return Ok(None);
            }
            let mut reservation = None;
            if applied_proposals.current_standalone != Some(true) {
                let change = ledger_change(&accepted.ledger, &ledger, &proposed.terms)?;
                if let Some(LedgerChange::Reservation(entry) | LedgerChange::Outcome(entry)) =
                    change.filter(|_| held)
                {
                    // The claim as the same batch's answer proved it.
                    let claim = self.app.claim_evidence(&entry.obligation).await?;
                    let Some(claim) = claim.filter(|claim| !claim.gone && !claim.view_lost) else {
                        return Ok(None);
                    };
                    let read = pubky_dispatch_client::app::ClaimRead {
                        view: claim.view,
                        entries: Vec::new(),
                    };
                    reads.keep(entry.obligation, Some(read));
                }
                match change {
                    Some(LedgerChange::Reservation(entry)) => {
                        if !current.opens_in_window(&proposed.terms, entry)? {
                            return Ok(None);
                        }
                        let claim = reads.read(self, &entry.obligation, false).await?;
                        let Some(claim) = claim else {
                            return Ok(None);
                        };
                        let of_claim = self.app.kept_claim_ops(&entry.obligation).await?;
                        let Some(((opening, seq), original)) = of_claim.iter().find_map(|op| {
                            // The reservation this read was asked to establish is the
                            // one being made; any other already applied.
                            let just_made = matches!(source, LedgerRead::Applied(_));
                            Some((
                                current.reservation(&self.app, op, entry, &claim, just_made)?,
                                op,
                            ))
                        }) else {
                            return Ok(None);
                        };
                        // The state to count is the verified one: a later signed `done` wins
                        // over a read that still shows the failure (Paykit spec 8.3, `failed`
                        // releases), and a state that doesn't verify establishes nothing.
                        let results = super::evidence::ClaimResults::new(
                            &self.app, &of_claim, &signers, &accepted, &current,
                        );
                        let ClaimClass::Verified(opening) = classify_claim(
                            Some(&claim),
                            entry.attempt_id,
                            entry.obligation,
                            &[(opening, seq)],
                            |state, opened| results.confirms(entry.attempt_id, state, opened, None),
                        ) else {
                            return Ok(None);
                        };
                        // The service proved both operations in the same reservation batch.
                        if signers
                            .keep(
                                entry.attempt_id.to_text(),
                                original.op.doc_hash()?,
                                current.cert.signed(),
                            )
                            .is_none()
                        {
                            return Ok(None);
                        }
                        if ledger.count > accepted.ledger.count {
                            reservation = Some(KeptOp {
                                cert: current.cert.signed().clone(),
                                ..original.clone()
                            });
                        }
                        claims.insert(entry.attempt_id, opening);
                    }
                    // An outcome written for an attempt a confirmation counted spent for good,
                    // in a successor that passed the checks above, needs no claim; a successor
                    // changing several entries is judged entry by entry in the copy below
                    // ([`super::outcomes::needs_no_claim`]).
                    Some(LedgerChange::Outcome(entry))
                        if super::outcomes::needs_no_claim(
                            &entry.attempt_id,
                            &counted_attempts,
                        ) => {}
                    Some(LedgerChange::Outcome(entry)) => {
                        let claim = reads.read(self, &entry.obligation, false).await?;
                        let of_claim = self.app.kept_claim_ops(&entry.obligation).await?;
                        let joined = of_claim
                            .iter()
                            .any(|op| current.applied_outcome(&self.app, op, entry));
                        recovered_copy = !joined;
                        claim_moved = !claim.is_some_and(|claim| {
                            super::evidence::still_as_written(entry, &claim, self.app_id())
                        });
                    }
                    None => recovered_copy = true,
                }
                if recovered_copy
                    && (held
                        || applied_proposals.current_standalone.is_some()
                        || !Box::pin(self.copied_successor(
                            &accepted,
                            &signers,
                            &current,
                            &ledger,
                            &exact_grant,
                            &counted_attempts,
                            &mut payer_history,
                        ))
                        .await?)
                {
                    return Ok(None);
                }
            }
            if ledger.count > accepted.ledger.count {
                compaction = Some(LedgerCompaction {
                    before: checkpoint
                        .later
                        .as_ref()
                        .unwrap_or(&approval.ledger_write)
                        .clone(),
                    after: evidence.clone(),
                    opening: reservation,
                });
            }
        }
        let Some(at) = self.service_time() else {
            return Ok(None);
        };
        let mut complete = complete;
        let needs_inventory = match source {
            LedgerRead::Inventory => true,
            LedgerRead::Outcome { .. }
                if !checkpoint.followed() || current.revision != accepted.application.revision =>
            {
                true
            }
            // Resumed on a confirmation that read nothing in full: a complete history the
            // wallet gives since is read in full once, as after a restore (Paykit spec 8.3,
            // Resuming the same executor). Without one, the executor's own lookups stand.
            LedgerRead::Outcome { .. }
                if !checkpoint.read_in_full() && !accepted.granted_again() =>
            {
                match self.read_wallet_history().await {
                    Some(None) => false,
                    Some(read) => {
                        complete = read;
                        true
                    }
                    None => true,
                }
            }
            LedgerRead::Outcome { .. } => false,
            // Exactly the version the batch's answer gave this app's own write: a later one,
            // held or read, may be another installation's.
            LedgerRead::Applied(revision) if revision == current.revision => {
                recovered_copy || claim_moved
            }
            LedgerRead::Applied(_) => return Ok(None),
        };
        // The copies held never stand for a full read.
        if held && needs_inventory {
            return Ok(None);
        }
        if compaction.is_some() {
            signers.retain(&ledger);
        }
        // Only a read accepted here marks what this installation keeps of a dropped attempt.
        // Where none is accepted again (the grant changes, a handoff or end intervenes, a
        // successor can't be verified, or two writes land between reads) a sighting in those
        // facts stays after the journal entry is pruned, or for good where there is none.
        // That costs only storage: a sighting counts only for an attempt the ledger lists
        // (`sighted_of`), so it never counts or releases anything (Paykit spec 7.2, 8.3).
        let listed: std::collections::HashSet<_> = ledger_attempts(&ledger)
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        let dropped = ledger_attempts(&accepted.ledger)
            .into_iter()
            .map(|(id, _)| id)
            .filter(|id| !listed.contains(id))
            .collect();
        // What every confirmed resume counted spent for good is spent whatever is read, on
        // every path that counts, a complete history's included, and its obligation is never
        // paid automatically again: a later restore keeps it (Paykit spec 8.3, Resuming on
        // confirmation). Only a resume confirmed since the last restore lets the executor's own
        // lookups answer, for the attempts this installation journaled after it, and stands
        // for the compaction receipts it had none for.
        let resume = checkpoint
            .resumed
            .as_ref()
            .filter(|resumed| resumed.current)
            .map(|resumed| {
                resumed
                    .uncovered
                    .get()
                    .ok_or_else(crate::PaykitError::corrupt)
            })
            .transpose()?;
        let mut resume_held: std::collections::HashSet<[u8; 32]> = spent_for_good
            .iter()
            .map(|(_, obligation)| *obligation)
            .collect();
        let resume_spent: std::collections::HashSet<_> =
            spent_for_good.iter().map(|(id, _)| *id).collect();
        let result = |usage,
                      ledger,
                      grant,
                      compaction,
                      facts,
                      pending_at_method,
                      resume_held,
                      same_executor| {
            ReconciledLedger {
                resume_held,
                same_executor,
                unkept: UnkeptReads::default(),
                signers,
                facts,
                pending_at_method,
                shown_done: Vec::new(),
                applied_proposals: applied_proposals.suffixes,
                compaction,
                at_initial_ledger: current.revision == approval.ledger.revision,
                at,
                terms: proposed.terms.clone(),
                dropped,
                ledger,
                usage,
                evidence: evidence.clone(),
                grant,
                current: Condition::RecordCurrent {
                    key: ledger_key,
                    revision: current.revision,
                    deleted: false,
                },
            }
        };
        if !needs_inventory {
            // Counted with no claim read, but never without a payment this installation saw.
            let seen: HashMap<_, _> = self
                .sighted_of(&ledger, asks_without_reads)
                .await?
                .into_iter()
                .chain(resume_spent.iter().copied())
                .map(|id| {
                    let paid = paykit_lib::allowances::AttemptEvidence {
                        paid: true,
                        ..Default::default()
                    };
                    (id, paid)
                })
                .collect();
            let Ok(counted) = usage(&proposed.terms, &ledger, &seen, at) else {
                return Ok(None);
            };
            return Ok(Some(result(
                counted,
                ledger,
                exact_grant,
                compaction,
                Default::default(),
                Vec::new(),
                resume_held,
                false,
            )));
        }
        // The account-wide history when the method gives one; else, for an executor never
        // restored, or confirmed resumed since its last restore, that has held every grant of
        // the Allowance, its own method's answer for each attempt its ledger lists (Paykit
        // spec 8.3, Own lookups outside a restore). A restored executor needs the
        // account-wide history (Paykit spec 8.3, Resuming the same executor) or its user's
        // confirmation (Resuming on confirmation). This version writes no repair.
        let own_grants = accepted
            .record
            .grants
            .iter()
            .all(|entry| entry.grant.app_id == self.app_id());
        let mut own_lookups = false;
        let mut same_executor = false;
        // What a complete history shows of each attempt it lists: whether running, and whether
        // made. Its own answers alone, never the word given for it on an attempt it doesn't
        // show ([`super::hold_later_attempts`]); own lookups are none.
        let mut listed = HashMap::new();
        // A complete history the caller already read is the one this read takes: the method
        // is asked once (Paykit spec 8.3, Resuming the same executor).
        let history_read = match complete {
            Some(complete) => Some(Some(complete)),
            None if accepted.granted_again() => Some(None),
            None => self.read_wallet_history().await,
        };
        let inventory = match history_read {
            // The continuation from the checkpoint is verified above, so the complete history
            // is all Resuming the same executor needs, unless the restored state holds an
            // earlier confirmation: then the user is asked again (Paykit spec 8.3, Resuming on
            // confirmation).
            Some(Some(_)) if needs_resume_confirmation(checkpoint, true, true) => {
                return Err(crate::Refusal::HeldForUser(
                    crate::HeldForUserReason::AllowanceNotResumedAfterRestore,
                )
                .into())
            }
            Some(Some(handoffs)) => {
                listed.extend(handoffs.iter().map(|d| {
                    let pending = d.outcome == crate::rail::RailOutcome::Pending;
                    let paid = matches!(d.outcome, crate::rail::RailOutcome::Paid(_));
                    (d.attempt_id, (pending, paid))
                }));
                let mut inventory = super::Inventory::from(handoffs);
                same_executor = checkpoint.restored;
                // After a resume confirmed since the restore, another installation's later
                // attempt stays reserved until it is `done`, whatever the history answers
                // short of paid, as under the own lookups (Paykit spec 8.3, Resuming on
                // confirmation).
                if resume.is_some() {
                    let later = Box::pin(self.later_attempts_of_others(
                        &proposed.terms.asset,
                        &ledger,
                        &resume_spent,
                    ))
                    .await?;
                    resume_held.extend(later.iter().map(|(_, obligation)| *obligation));
                    super::hold_later_attempts(
                        &mut inventory,
                        later.into_iter().map(|(handoff, _)| handoff).collect(),
                    );
                }
                Some(inventory)
            }
            // Own lookups only for an executor that needs no resume confirmation without a
            // complete history: never restored, or confirmed since its last restore. They keep
            // what they see, so a trial, which always passes a complete history, never takes
            // them.
            Some(None)
                if recording
                    && !needs_resume_confirmation(checkpoint, false, true)
                    && own_grants =>
            {
                own_lookups = true;
                let resumed = resume.as_ref().map(|_| &resume_spent);
                let (inventory, unjournaled) =
                    Box::pin(self.own_attempts_inventory(&proposed.terms.asset, &ledger, resumed))
                        .await?;
                // A paid answer is kept as seen at once, whether or not the rest of the
                // lookups answer: one for an attempt this installation never journaled, such
                // as another installation's of the App ID, takes the claim's deadline, as the
                // sightings below do (Paykit spec 7.1, No new attempt once paid; 7.2, "Failed
                // means definitively not paid").
                for (id, obligation) in unjournaled {
                    let source = crate::journal::PaidSource::PaidHistory;
                    let to_keep = self
                        .sighting_to_keep(&id, obligation, source, None, false, &mut reads)
                        .await?;
                    if let Some(deadline) = to_keep {
                        self.saw_paid(&id, obligation, source, deadline).await?;
                    }
                }
                match inventory {
                    Some((inventory, others)) => {
                        resume_held.extend(others);
                        Some(inventory)
                    }
                    None => None,
                }
            }
            // Held until the user confirms a resume, where one can be offered: the host
            // learns so, and how to go on (Paykit spec 8.3, Resuming on confirmation).
            Some(None) if own_grants => {
                return Err(crate::Refusal::HeldForUser(
                    crate::HeldForUserReason::AllowanceNotResumedAfterRestore,
                )
                .into())
            }
            Some(None) | None => None,
        };
        let Some(inventory) = inventory else {
            return Ok(None);
        };
        // The complete history lists these attempts: each one this installation journaled is
        // never handed off again, as wherever the method's history shows this app's attempt
        // (Paykit spec 7.2, No second execution). Own lookups went through the verdict, which
        // keeps it there.
        // A trial keeps nothing, and hands them to its caller ([`ReconciledLedger::unkept`]).
        let mut unkept = UnkeptReads::default();
        // Each with whether the history shows it running, which keeps the doubt it leaves as the
        // verdict on the same answer would (Paykit spec 8.3, Pending holds a failure), and
        // whether it shows it made, whose sighting is kept after it.
        for (id, obligation) in ledger_attempts(&ledger) {
            let Some(&(pending, paid)) = listed.get(&id) else {
                continue;
            };
            if recording {
                self.keep_history_listed(&id, &obligation, pending, paid)
                    .await?;
            } else {
                unkept.listed.push((id, obligation, pending));
            }
        }
        let mut compactions: Vec<_> = if ledger.count == 0 {
            Vec::new()
        } else {
            self.local_scan::<LedgerCompaction>(&key::ledger_compactions(&ledger_key))
                .await?
                .into_iter()
                .map(|(_, row)| (row, Purpose::Established))
                .collect()
        };
        if let Some(receipt) = &compaction {
            if !compactions.iter().any(|(held, _)| held == receipt) {
                compactions.push((receipt.clone(), Purpose::Evidence));
            }
        }
        // An open claim reserves its entry even before handoff (Paykit spec 8.3).
        // Terminal entries only need a claim read when attributing a wallet attempt.
        let handed_off: HashMap<_, _> = inventory
            .handoffs
            .iter()
            .map(|d| (d.attempt_id, d))
            .collect();
        // The sighting each `done` entry the history lists holds, read once from the local
        // store, before anything below writes one: it decides which claims are read, and the
        // sightings kept below read it again from here. A sighting of another obligation
        // fails the read as corrupt, as it does wherever a sighting is read.
        let mut held = HashMap::new();
        if checkpoint.read_in_full() {
            for entry in ledger.entries.iter().filter(|entry| {
                entry.outcome == Some(EntryOutcome::Done)
                    && handed_off.contains_key(&entry.attempt_id)
            }) {
                let seen = self
                    .held_sighting(&entry.attempt_id, entry.obligation)
                    .await?;
                held.insert(entry.attempt_id, seen);
            }
        }
        // Each attempt, of those, whose claim and payer record aren't read again, and which
        // counts as sighted ([`skips_claim_read`]). This rests on a `done` entry counting
        // spent whatever is seen: the skip can lift a hold, never lower the usage counted
        // (Paykit spec 8.3).
        //
        // An attempt a confirmed resume counted spent for good is not one of them: it counts
        // spent whatever is read (`sighted` below), but its claim and its payer record are
        // still read, so a `done` claim or a dated proof is copied into the ledger and a
        // payment seen made is kept as seen, as for any attempt (Paykit spec 8.3, Outcomes in
        // the ledger; 7.1, No new attempt once paid). Counting spent alone writes nothing and
        // keeps no sighting.
        let settled: std::collections::HashSet<_> = ledger
            .entries
            .iter()
            .filter(|entry| {
                skips_claim_read(
                    entry,
                    handed_off.contains_key(&entry.attempt_id),
                    checkpoint.read_in_full(),
                    held.get(&entry.attempt_id).and_then(Option::as_ref),
                )
            })
            .map(|entry| entry.attempt_id)
            .collect();
        let mut settled_payments = Vec::new();
        let entries: Vec<_> = ledger
            .entries
            .iter()
            .filter(|entry| {
                !claims.contains_key(&entry.attempt_id)
                    && !settled.contains(&entry.attempt_id)
                    && (entry.outcome != Some(EntryOutcome::Done)
                        || handed_off.contains_key(&entry.attempt_id))
            })
            .collect();
        let failed: Vec<_> = ledger
            .failed
            .iter()
            .filter(|item| !settled.contains(&item.attempt_id))
            .collect();
        // An obligation's claim read tolerates an unreachable service only where every
        // attempt of it here was counted.
        let mut uncounted: HashMap<[u8; 32], bool> = HashMap::new();
        for (obligation, attempt) in entries
            .iter()
            .map(|e| (e.obligation, e.attempt_id))
            .chain(failed.iter().map(|e| (e.obligation, e.attempt_id)))
        {
            *uncounted.entry(obligation).or_default() |= !counted_attempts.contains(&attempt);
        }
        for (obligation, uncounted) in &uncounted {
            reads.read(self, obligation, !uncounted).await?;
        }
        if !entries.is_empty() || !failed.is_empty() {
            let ops = self.claim_ops(uncounted.keys().copied()).await?;
            let results = super::evidence::ClaimResults::new(
                &self.app,
                &ops,
                &checkpoint.signers,
                &accepted,
                &current,
            );
            let accepted_entries: HashMap<_, _> = accepted
                .ledger
                .entries
                .iter()
                .map(|e| (e.attempt_id, e))
                .collect();
            let openings = || {
                ops.iter()
                    .map(|op| (op, Purpose::Evidence))
                    .chain(compactions.iter().filter_map(|(receipt, purpose)| {
                        receipt.opening.as_ref().map(|op| (op, *purpose))
                    }))
            };
            for entry in entries {
                let read = reads.held(&entry.obligation);
                let candidates: Vec<_> = read
                    .map(|read| {
                        openings()
                            .filter_map(|(op, purpose)| {
                                let op = checkpoint.signers.original(entry.attempt_id, op)?;
                                accepted.application.opening_for(
                                    &self.app,
                                    &op,
                                    &entry.obligation,
                                    entry.attempt_id,
                                    read,
                                    Some((&exact_grant, entry.at)),
                                    purpose,
                                )
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let class = classify_claim(
                    read,
                    entry.attempt_id,
                    entry.obligation,
                    &candidates,
                    |claim, seq| results.confirms(entry.attempt_id, claim, seq, None),
                );
                let shown = match class {
                    ClaimClass::Verified(claim) => {
                        claims.insert(entry.attempt_id, claim);
                        continue;
                    }
                    // Counted spent whatever else the claim shows, or whether it can be read:
                    // only a verified claim or a signed `done` adds anything ([`counted_shown`]).
                    ClaimClass::Shown(shown) if resume_spent.contains(&entry.attempt_id) => {
                        if let Some(kept) = counted_shown(shown) {
                            unverified.insert(entry.attempt_id, kept);
                        }
                        continue;
                    }
                    ClaimClass::Shown(shown) => shown,
                };
                let Some(read) = read else {
                    if shown != super::ClaimShows::Gone {
                        unverified.insert(entry.attempt_id, shown);
                    }
                    continue;
                };
                if let Some(payment) = handed_off.get(&entry.attempt_id).filter(|payment| {
                    matches!(payment.outcome, crate::rail::RailOutcome::Paid(_))
                        && settled_after_accepted_payment(
                            read,
                            accepted_entries.get(&entry.attempt_id).copied(),
                            accepted.application.at_ms,
                            entry,
                            self.app_id(),
                        )
                }) {
                    claims.insert(
                        entry.attempt_id,
                        super::ReservationClaim {
                            obligation: entry.obligation,
                            state: paykit_lib::allowances::ClaimState::Done,
                        },
                    );
                    settled_payments.push((*payment).clone());
                } else if read.view.rebuilt
                    || read.view.divergent
                    || read.view.attempt(&entry.attempt_id.to_bytes()).is_some()
                {
                    // An uncertain view or an attempt without its bound opening doesn't
                    // establish that this claim has disappeared. This also holds an entry whose
                    // `done` only the read shows, so of an entry only a signed `done` this app
                    // holds reaches the count below.
                    return Ok(None);
                } else if shown != super::ClaimShows::Gone {
                    unverified.insert(entry.attempt_id, shown);
                }
            }
            for entry in failed {
                let read = reads.held(&entry.obligation);
                let candidates: Vec<_> = read
                    .map(|read| {
                        openings()
                            .filter_map(|(op, purpose)| {
                                let op = checkpoint.signers.original(entry.attempt_id, op)?;
                                current.opening_for(
                                    &self.app,
                                    &op,
                                    &entry.obligation,
                                    entry.attempt_id,
                                    read,
                                    Some((&exact_grant, 0)),
                                    purpose,
                                )
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                // What the claim shows counts as the shared rule says; nothing is decided
                // here, before the proofs are read and copied (Paykit spec 8.3).
                match classify_claim(
                    read,
                    entry.attempt_id,
                    entry.obligation,
                    &candidates,
                    |claim, seq| results.confirms(entry.attempt_id, claim, seq, None),
                ) {
                    ClaimClass::Verified(claim) => {
                        claims.insert(entry.attempt_id, claim);
                    }
                    // Counted spent whatever else the claim shows; a signed `done` is still
                    // kept ([`counted_shown`]).
                    ClaimClass::Shown(shown) if resume_spent.contains(&entry.attempt_id) => {
                        if let Some(kept) = counted_shown(shown) {
                            unverified.insert(entry.attempt_id, kept);
                        }
                    }
                    // An uncertain view, or one that still lists the attempt without its
                    // bound opening, doesn't establish that the claim is gone: it is kept as
                    // shown, so the count doesn't take the claim as gone (Paykit spec 8.3).
                    ClaimClass::Shown(super::ClaimShows::Gone)
                        if read.is_some_and(|read| {
                            read.view.rebuilt
                                || read.view.divergent
                                || read.view.attempt(&entry.attempt_id.to_bytes()).is_some()
                        }) =>
                    {
                        unverified.insert(entry.attempt_id, super::ClaimShows::Gone);
                    }
                    ClaimClass::Shown(super::ClaimShows::Gone) => {}
                    ClaimClass::Shown(shown) => {
                        unverified.insert(entry.attempt_id, shown);
                    }
                }
            }
        }
        let (facts, undated) = Box::pin(self.allowance_outcomes(
            &ledger,
            &claims,
            &handed_off,
            &settled,
            &mut payer_history,
        ))
        .await?;
        let undated: std::collections::HashSet<_> = undated.into_iter().collect();
        // Every payment seen made by a strong source is kept the moment it is seen, and the
        // count reads first what was ever seen: a later read, an expired claim or a deleted
        // record can't take it back (Paykit spec 8.3, `failed` releases). A weak source, an
        // undated proof or a claim read showing `done` unsigned, counts while a read shows
        // it and is not kept ([`crate::journal::PaidSource::is_strong`]). The obligation is
        // named paid with the sighting, in the same commit, whatever showed the payment:
        // what the app has seen is kept for the obligation, not only while the claim, the
        // payer record or the SETTLED mark still shows it (Paykit spec 7.1, No new attempt
        // once paid).
        //
        // A settled tombstone keeps only the standing of the method's proof until the payer
        // record corroborates it below, so no later read skips its claim
        // ([`skips_claim_read`]) and a failed corroboration holds every read (Paykit spec 8.3).
        let corroborating: std::collections::HashSet<_> = settled_payments
            .iter()
            .map(|payment| payment.attempt_id)
            .collect();
        let mut corroborated = Vec::new();
        // The strong sightings a trial would keep, which it counts as kept without keeping
        // them, so it counts as the read after the confirmation does.
        let mut unrecorded = HashMap::new();
        for (id, obligation) in ledger_attempts(&ledger) {
            // Counting an attempt spent at a confirmation is no sighting, and suppresses none:
            // only what was read below shows a payment made.
            let Some(shown) = inventory_sighting(
                facts.get(&id).is_some_and(|fact| fact.paid),
                claims.get(&id).map(|claim| claim.state),
                unverified.get(&id).copied(),
                handed_off
                    .get(&id)
                    .is_some_and(|d| matches!(d.outcome, crate::rail::RailOutcome::Paid(_))),
            ) else {
                continue;
            };
            // The claim's deadline for the sighting: an unreachable claim of a counted
            // obligation gives none, and the sighting takes the journal's (Paykit spec 8.3,
            // Resuming on confirmation).
            let counted = counted_attempts.contains(&id);
            if counted {
                reads.read(self, &obligation, true).await?;
            }
            let pending = corroborating.contains(&id);
            let proof = crate::journal::PaidSource::MethodProof;
            let source = if pending && shown.standing() > proof.standing() {
                proof
            } else {
                shown
            };
            let Some(deadline) = self
                .sighting_to_keep(
                    &id,
                    obligation,
                    source,
                    held.get(&id).copied(),
                    pending,
                    &mut reads,
                )
                .await?
            else {
                continue;
            };
            if recording {
                self.saw_paid(&id, obligation, source, deadline).await?;
            } else if source.is_strong() {
                unrecorded.insert(id, obligation);
                unkept.sightings.insert(
                    id,
                    crate::pay::KeptSighting {
                        attempt: id,
                        obligation,
                        source,
                        deadline,
                    },
                );
            }
            if pending {
                corroborated.push((id, obligation, shown, deadline));
            }
        }
        let asks = |entry: &LedgerEntry| {
            !settled.contains(&entry.attempt_id)
                && asks_after_reads(
                    entry,
                    claims.get(&entry.attempt_id).map(|claim| claim.state),
                    handed_off.contains_key(&entry.attempt_id),
                )
        };
        let mut sighted = self.sighted_of(&ledger, asks).await?;
        sighted.extend(
            asked_attempts(&ledger, asks)
                .into_iter()
                .filter(|(id, obligation)| unrecorded.get(id) == Some(obligation))
                .map(|(id, _)| id),
        );
        sighted.extend(&settled);
        // What a confirmation counted spent counts as seen paid, for the count only: its
        // verdict writes only what a claim or a dated proof read above shows ([`Verdict`]).
        sighted.extend(&resume_spent);
        let mut retired = if ledger.count == 0 {
            HashMap::new()
        } else {
            let read = CompactionRead {
                target: &ledger_target,
                key: ledger_key,
                accepted: &accepted,
                grant: exact_grant,
                current: &current,
                ledger: &ledger,
            };
            let Some(retired) = read.payments(&self.app, &compactions, resume.unwrap_or_default())
            else {
                return Ok(None);
            };
            retired
        };
        // A complete history must list each payment a compaction retired, or the compaction
        // isn't verified and usage holds. Under own lookups every compaction is this
        // executor's own write and its payments stay spent in the totals, so they need no
        // lookup: the lookups cover only the attempts that aren't `done` (Paykit spec 8.3,
        // Own lookups outside a restore; Compaction).
        if own_lookups {
            retired.retain(|_, entry| !matches!(entry, Retired::Paid(_)));
        }
        let pending_at_method: Vec<_> = ledger_attempts(&ledger)
            .into_iter()
            .map(|(id, _)| id)
            .filter(|id| {
                // Listed pending on no word of the method's, one is held by its obligation.
                !inventory.no_word.contains(id)
                    && handed_off
                        .get(id)
                        .is_some_and(|d| matches!(d.outcome, crate::rail::RailOutcome::Pending))
            })
            .collect();
        let shown_done = unverified
            .iter()
            .filter(|(_, shown)| **shown == super::ClaimShows::ShownDone)
            .map(|(id, _)| *id)
            .collect();
        // The count and the outcomes copied into the ledger take the same verdicts.
        let Some(Accounting {
            counted,
            unclassified,
            writes,
        }) = reconciled_usage(
            inventory,
            &proposed.terms,
            &ledger,
            &claims,
            &unverified,
            &mut retired,
            facts,
            &undated,
            &sighted,
            at,
        )
        else {
            return Ok(None);
        };
        // Payments of this Allowance the complete history lists that the ledger and every
        // receipt here leave unaccounted: under a confirmed resume they may be the compacted
        // payments its totals stand for, and only if they add up to those totals exactly
        // (Paykit spec 8.3, Resuming on confirmation; Paykit wire 5.5).
        let mut confirmed_compacted: Vec<u128> = Vec::new();
        if !unclassified.is_empty() || !settled_payments.is_empty() {
            let records: Vec<_> = payer_history
                .activities(self)
                .await?
                .into_iter()
                .map(|(_, activity)| activity)
                .collect();
            for handoff in unclassified.into_iter().chain(settled_payments) {
                let crate::rail::RailOutcome::Paid(method) = &handoff.outcome else {
                    return Ok(None);
                };
                let mut related = records.iter().filter_map(|activity| {
                    let proof = activity.proof.as_ref()?;
                    let Body::PaymentProof(paid) = proof.body() else {
                        return None;
                    };
                    (paid.attempt_id == handoff.attempt_id).then_some((activity, proof, paid))
                });
                // A settled payment, a ledger entry's included, is reconciled with the ledger by
                // the payer record's proof of it, a trial as much as any read: one whose proof
                // this installation hasn't received yet leaves usage unknown until it has
                // (Paykit spec 8.3, Resuming the same executor: "It reconciles each handoff
                // with the ledger and claims using its obligation, attempt, Allowance, asset
                // and transfer amount").
                let Some((activity, proof, paid)) = related.next() else {
                    return Ok(None);
                };
                if related.next().is_some()
                    || proof.sender() != self.identity()
                    || paid.proof != method.proof
                {
                    return Ok(None);
                }
                let natural = activity.natural_key(&self.identity())?;
                let target = crate::activity::ActivityTarget::payer(natural);
                let expected = self.activity_key(&target)?;
                let record = target.record_target();
                let read = payer_history.read(self, &target, expected).await?;
                if let RecordRead::Kept { reason, .. } = read.as_ref() {
                    if let Some(stop) = crate::pay::kept_read_stop(reason) {
                        return Err(stop.into());
                    }
                }
                let dated = self.app.kept_record_op(&expected).await?.is_some_and(|op| {
                    AppliedRecord::retained(&self.app, &record, &op)
                        .is_some_and(|write| write.dates_payment_proof(&self.app, proof))
                });
                if !dated {
                    return Ok(None);
                }
                let binding = activity.binding()?;
                let (request, occurrence) = match binding {
                    RecordBinding::Request { .. } => (
                        crate::periods::request_for_payment(activity, activity, &binding),
                        None,
                    ),
                    RecordBinding::Period { billing_period, .. } => (
                        records.iter().find_map(|parent| {
                            crate::periods::request_for_payment(parent, activity, &binding)
                        }),
                        Some(billing_period),
                    ),
                    RecordBinding::Unrequested => (None, None),
                };
                let requested = request.and_then(|(original, _)| {
                    RequestedPayment::bind(activity, original, proof, occurrence)
                });
                if binding != RecordBinding::Unrequested && requested.is_none() {
                    return Ok(None);
                }
                let signed_amount = match &requested {
                    Some(verified) => verified.requested_amount(),
                    None => paid.amount.as_ref(),
                };
                let obligation = requested.as_ref().map(|payment| {
                    self.obligation(
                        &activity.counterparty,
                        &payment.request.hash(),
                        occurrence.map_or(0, |p| p.start_secs()),
                    )
                });
                let this_allowance = activity.counterparty == checkpoint.counterparty
                    && paid.allowance_id.as_ref() == Some(&id);
                if let Some(entry) = ledger
                    .entries
                    .iter()
                    .find(|e| e.attempt_id == handoff.attempt_id)
                {
                    // Only a paid tombstone reaches this branch. Its accepted reservation
                    // pins the amount already matched to the method, including rounding.
                    if !this_allowance
                        || proof.cert().app_id() != self.app_id()
                        || obligation != Some(entry.obligation)
                        || signed_amount.is_none_or(|amount| amount.asset != entry.asset)
                    {
                        return Ok(None);
                    }
                    continue;
                }
                let failed = ledger
                    .failed
                    .iter()
                    .find(|entry| entry.attempt_id == handoff.attempt_id);
                let compacted = retired.get(&handoff.attempt_id);
                let (compacted, failed) = match (compacted, failed) {
                    (Some(Retired::PreviouslyFailed(_)), Some(_)) => return Ok(None),
                    (Some(Retired::PreviouslyFailed(entry)), None) => (None, Some(entry)),
                    (Some(Retired::Paid(entry)), failed) => (Some(entry), failed),
                    (None, failed) => (None, failed),
                };
                if compacted.is_some() || failed.is_some() {
                    if !this_allowance
                        || signed_amount.is_none_or(|nominal| nominal.asset != handoff.amount.asset)
                        || !obligation.is_some_and(|obligation| {
                            compacted_transfer_matches(
                                obligation,
                                &handoff.amount,
                                compacted,
                                failed,
                                &proposed.terms.asset,
                            )
                        })
                    {
                        return Ok(None);
                    }
                    retired.remove(&handoff.attempt_id);
                    continue;
                }
                // A transfer that differs from the amount signed, as an endpoint's rounding
                // gives, counts only where the journal or the payee's receipt binds it. A
                // payment of this Allowance is bound otherwise, under a confirmed resume
                // only: the ledger's signed totals count transfers, and the transfers here
                // must add up to the totals the confirmation holds exactly, below
                // ([`confirmed_compaction_matches`]; Paykit spec 8.3, Resuming on
                // confirmation; Paykit wire 5.5).
                let confirmed_totals = this_allowance && resume.is_some_and(|(count, _)| count > 0);
                // A transfer is never less than the amount requested, in its asset (Paykit
                // wire 5.5): a rounded transfer below it binds nothing.
                if confirmed_totals
                    && signed_amount.is_some_and(|signed| {
                        signed.asset != handoff.amount.asset
                            || handoff.amount.value.scaled() < signed.value.scaled()
                    })
                {
                    return Ok(None);
                }
                if signed_amount != Some(&handoff.amount) && !confirmed_totals {
                    let Some(obligation) = obligation.filter(|_| !this_allowance) else {
                        return Ok(None);
                    };
                    let entry = self
                        .journal_entry_on(&handoff.attempt_id, &obligation)
                        .await?;
                    let amount_proven = match entry {
                        Some(entry) if entry.transfer_bound.is_some() => {
                            entry.paid_amount()?.as_ref() == Some(&handoff.amount)
                                && self.journal_matches_paid_proof(&entry, proof)?
                        }
                        _ => requested.as_ref().is_some_and(|verified| {
                            verified.receipted_amount(activity, &handoff.amount)
                        }),
                    };
                    if !amount_proven {
                        return Ok(None);
                    }
                }
                if !this_allowance {
                    continue;
                }
                if let Some(obligation) = obligation {
                    // The opening after the accepted ledger excludes lawful compaction
                    // before that checkpoint. A direct reservation successor only
                    // compacts existing final entries by the ordinary ledger rule.
                    // The claim is read for the evidence it brings. That of an attempt a
                    // confirmation counted spent that can't be reached is no read: the check
                    // below runs on the evidence already held, and the confirmed totals answer
                    // for the payment. A later attempt of the same obligation isn't counted, so
                    // its claim must be read (Paykit spec 8.3, Resuming on confirmation).
                    let counted = resume_spent.contains(&handoff.attempt_id);
                    reads.read(self, &obligation, counted).await?;
                    let of_claim = self.app.kept_claim_ops(&obligation).await?;
                    if of_claim.iter().any(|op| {
                        accepted.application.opening_after(
                            &self.app,
                            op,
                            &exact_grant,
                            &obligation,
                            handoff.attempt_id,
                        )
                    }) {
                        let alarm = self
                            .app
                            .raise_rollback(crate::protocol::BACKUP_NAME, MISSING_PAYMENT)
                            .await?;
                        return Err(pubky_dispatch_client::app::AppError::Alarm(alarm).into());
                    }
                }
                if resume.is_some_and(|(count, _)| count > 0)
                    && handoff.amount.asset == proposed.terms.asset
                {
                    confirmed_compacted.push(handoff.amount.value.scaled());
                    continue;
                }
                return Ok(None);
            }
        }
        if !confirmed_compacted.is_empty()
            && !confirmed_compaction_matches(&confirmed_compacted, resume)
        {
            return Ok(None);
        }
        // A later signed claim can confirm a compacted failure even after method
        // history has expired. Its accepted transition already accounts for it once.
        if retired
            .values()
            .any(|entry| matches!(entry, Retired::Paid(_)))
        {
            return Ok(None);
        }
        // Each settled tombstone the payer record corroborated now keeps what it shows; a
        // trial keeps nothing, and hands what it would keep to its caller.
        for (id, obligation, source, deadline) in corroborated {
            if recording {
                self.saw_paid(&id, obligation, source, deadline).await?;
            } else if source.is_strong() {
                unkept.sightings.insert(
                    id,
                    crate::pay::KeptSighting {
                        attempt: id,
                        obligation,
                        source,
                        deadline,
                    },
                );
            }
        }
        let mut read = result(
            counted,
            ledger,
            exact_grant,
            compaction,
            writes,
            pending_at_method,
            resume_held,
            same_executor,
        );
        read.unkept = unkept;
        read.shown_done = shown_done;
        Ok(Some(read))
    }
}

/// What the inventory keeps as the sighting of an attempt from what it holds:
/// `paid_on_record`, a proof on a dated write of the payer record; `verified`, the claim
/// state the reservation established, from the attempt's signed entries, or `done` for a
/// handed-off payment the method's history shows paid on a claim settled after the ledger
/// accepted it; `shown`, what an unverified read shows; and `history_paid`, the method's
/// history listing it paid. A dated proof on the
/// record, then a `done` the reservation established, kept as a signed `done`, then the
/// history's word, whatever the claim shows: a `done` nothing established is no sighting of
/// its own. Each names the obligation paid, so a
/// later read that shows the attempt `unknown`, a claim that is gone or rebuilt, or a record
/// written again without its proof doesn't hide it, and no confirmation of a doubt passes it
/// (Paykit spec 7.1, No new attempt once paid; 8.3).
fn inventory_sighting(
    paid_on_record: bool,
    verified: Option<ClaimState>,
    shown: Option<super::ClaimShows>,
    history_paid: bool,
) -> Option<crate::journal::PaidSource> {
    use crate::journal::PaidSource;
    if paid_on_record {
        Some(PaidSource::PayerProof { dated: true })
    } else if verified == Some(ClaimState::Done) || shown == Some(super::ClaimShows::SignedDone) {
        Some(PaidSource::SignedDone)
    } else if history_paid {
        Some(PaidSource::PaidHistory)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::named_deadline;
    use paykit_lib::allowances::EntryOutcome;

    #[test]
    fn test_counted_shown_keeps_only_a_signed_done() {
        // A signed `done` held without its opening, of an attempt a confirmation counted
        // spent, stays the payment seen made and an outcome the ledger takes; nothing else
        // the claim shows adds to the count (Paykit spec 7.1; 8.3, Resuming on confirmation).
        use super::super::{attempt_verdict, ClaimShows, MethodShows, Seen};
        let kept = counted_shown(ClaimShows::SignedDone);
        assert_eq!(kept, Some(ClaimShows::SignedDone));
        assert_eq!(
            inventory_sighting(false, None, kept, false),
            Some(crate::journal::PaidSource::SignedDone)
        );
        let verdict = attempt_verdict(Seen {
            claim: kept.unwrap_or(ClaimShows::Gone),
            dated_proof: false,
            undated_proof: false,
            sighted: true,
            method: MethodShows::Nothing,
        });
        assert_eq!(verdict.writes.claim, Some(ClaimState::Done));
        for shown in [ClaimShows::ShownDone, ClaimShows::Gone] {
            assert_eq!(counted_shown(shown), None, "{shown:?}");
        }
        // Counted spent alone, with nothing kept, writes no outcome.
        let alone = attempt_verdict(Seen {
            claim: ClaimShows::Gone,
            dated_proof: false,
            undated_proof: false,
            sighted: true,
            method: MethodShows::Nothing,
        });
        assert!(alone.counts.paid);
        assert_eq!(
            alone.writes,
            paykit_lib::allowances::AttemptEvidence::default()
        );
    }

    #[test]
    fn test_ledger_behind_kept_names_each_rollback() {
        // The one judgement of the ledger shown against the version kept (Paykit spec 8.3,
        // Last ledger version; Paykit wire 5.5).
        let at = |seq| ApplicationRef {
            generation: 1,
            seq,
            item_hash: [seq as u8; 32],
        };
        let version = |version| RecordVersion {
            generation: 1,
            version,
        };
        // A confirmed absence.
        assert_eq!(ledger_behind_kept(None, at(5)), Some(MISSING_LEDGER));
        // Another write built before the kept version.
        assert_eq!(
            ledger_behind_kept(Some((at(7), version(4))), at(5)),
            Some(EARLIER_LEDGER)
        );
        // The kept write itself, and writes built on it or later, raise nothing.
        assert_eq!(ledger_behind_kept(Some((at(5), version(4))), at(5)), None);
        assert_eq!(ledger_behind_kept(Some((at(7), version(5))), at(5)), None);
        assert_eq!(ledger_behind_kept(Some((at(9), version(7))), at(5)), None);
    }

    #[test]
    fn test_confirmed_compaction_matches_only_the_exact_totals() {
        // The history's unaccounted payments stand for the confirmed compacted totals only
        // when they add up to them in number and amount (Paykit spec 8.3, Resuming on
        // confirmation; Paykit wire 5.5).
        assert!(confirmed_compaction_matches(&[1, 2, 3], Some((3, 6))));
        // A payment more or less, or another amount, refuses.
        assert!(!confirmed_compaction_matches(&[1, 2, 3, 4], Some((3, 6))));
        assert!(!confirmed_compaction_matches(&[1, 2], Some((3, 6))));
        assert!(!confirmed_compaction_matches(&[1, 2, 4], Some((3, 6))));
        assert!(!confirmed_compaction_matches(&[3, 3], Some((3, 6))));
        // No confirmed totals, or a sum that overflows, matches nothing.
        assert!(!confirmed_compaction_matches(&[1], None));
        assert!(!confirmed_compaction_matches(&[u128::MAX, 1], Some((2, 0))));
    }

    #[test]
    fn test_inventory_sighting_takes_the_settled_evidence_before_the_history() {
        use super::super::ClaimShows;
        use crate::journal::PaidSource;
        let history = Some(PaidSource::PaidHistory);
        // The history's word whatever the claim shows: a `done` nothing signed verifies,
        // open, `unknown`, `failed`, or no listing at all.
        assert_eq!(
            inventory_sighting(false, None, Some(ClaimShows::ShownDone), true),
            history
        );
        assert_eq!(inventory_sighting(false, None, None, true), history);
        for state in [
            ClaimState::Open,
            ClaimState::Unknown,
            ClaimState::Failed { by_owner: true },
            ClaimState::Failed { by_owner: false },
        ] {
            assert_eq!(inventory_sighting(false, Some(state), None, true), history);
        }
        // A dated proof on the record, or a signed or verified `done`, is the settled
        // payment's own evidence, taken before the history.
        assert_eq!(
            inventory_sighting(true, None, Some(ClaimShows::ShownDone), true),
            Some(PaidSource::PayerProof { dated: true })
        );
        let signed = Some(PaidSource::SignedDone);
        assert_eq!(
            inventory_sighting(false, Some(ClaimState::Done), None, true),
            signed
        );
        assert_eq!(
            inventory_sighting(false, None, Some(ClaimShows::SignedDone), false),
            signed
        );
        // Nothing shows it paid: nothing is kept.
        assert_eq!(
            inventory_sighting(false, None, Some(ClaimShows::ShownDone), false),
            None
        );
    }

    #[test]
    fn test_named_deadline_is_the_claims_only_where_it_lists_the_attempt() {
        // Listed: the claim's, or the later of it and the own entry's.
        assert_eq!(named_deadline(true, Some(5), None), Some(5));
        assert_eq!(named_deadline(true, Some(5), Some(Some(9))), Some(9));
        assert_eq!(named_deadline(true, Some(9), Some(Some(5))), Some(9));
        assert_eq!(named_deadline(true, Some(5), Some(None)), None);
        assert_eq!(named_deadline(true, None, Some(Some(5))), None);
        // Not listed: a pin the claim carries is not the attempt's, so the record is kept
        // for good, whatever the own entry holds.
        assert_eq!(named_deadline(false, Some(5), None), None);
        assert_eq!(named_deadline(false, Some(5), Some(Some(9))), None);
        assert_eq!(named_deadline(false, None, None), None);
    }
    use paykit_lib::{Asset, AttemptId, Decimal};

    #[test]
    fn test_journal_less_period_receipt_uses_the_original_requests_selling_scope() {
        check_receipted_period(TestPeriod::FirstFixed, "subscriptions", None, true);
    }

    #[test]
    fn test_journal_less_fixed_rate_period_with_a_signed_destination_checks_receipt_scope() {
        check_receipted_period(TestPeriod::LaterFixed, "subscriptions", None, true);
    }

    #[test]
    fn test_journal_less_later_destination_proof_matches_the_original_label_and_reference() {
        check_receipted_period(
            TestPeriod::LaterFixed,
            "subscriptions",
            Some("subscription-1"),
            true,
        );
        check_receipted_period(
            TestPeriod::LaterFixed,
            "shipping",
            Some("subscription-1"),
            false,
        );
        check_receipted_period(
            TestPeriod::LaterFixed,
            "subscriptions",
            Some("subscription-2"),
            false,
        );
    }

    #[test]
    fn test_pruned_same_asset_period_needs_its_request_and_signed_destination() {
        check_receipted_period(
            TestPeriod::SameAsset,
            "subscriptions",
            Some("subscription-1"),
            true,
        );
        check_receipted_period(
            TestPeriod::SameAsset,
            "shipping",
            Some("subscription-1"),
            false,
        );
        check_receipted_period(
            TestPeriod::SameAsset,
            "subscriptions",
            Some("different"),
            false,
        );
    }

    #[test]
    fn test_one_time_history_checks_the_proofs_original_request() {
        use crate::testkit::{object, Party};
        use paykit_lib::records::ActivitySide;
        use serde_json::json;

        let payer = Party::new("alice", "wallet", &["paykit_pay", "paykit_contacts"]);
        let shop = Party::new(
            "bob",
            "counter",
            &["paykit_request", "paykit_settlements", "paykit_contacts"],
        );
        let request = shop.message(
            &payer,
            "paykit.payment_request",
            vec![],
            object(json!({
                "amount": {"asset": "btc", "value": "2"}, "proposal_expires_at": null,
                "payment_reference": "order-2"
            })),
        );
        let record = ActivityRecord::new(ActivitySide::Payer, shop.id());
        for (reference, matches) in [("order-2", true), ("other-order", false)] {
            let proof = payer.message(&shop, "paykit.payment_proof", vec![request.hash()], object(json!({
                "attempt_id": AttemptId::from_bytes([2; 16]).to_text(),
                "payment_reference": reference, "payment_endpoint_identifier": "btc-lightning-bolt11",
                "payment_app_id": pubky_dispatch_core::enc::zbase32_encode(&shop.app_id()), "proof": {}
            })));
            assert_eq!(
                RequestedPayment::bind(&record, &request, &proof, None)
                    .and_then(|verified| verified.requested_amount())
                    .is_some(),
                matches
            );
        }
    }

    #[test]
    fn test_one_time_history_counts_an_endpoint_no_rate_prices() {
        use crate::testkit::{object, Party};
        use paykit_lib::records::ActivitySide;
        use serde_json::json;

        let payer = Party::new("alice", "wallet", &["paykit_pay", "paykit_contacts"]);
        let shop = Party::new(
            "bob",
            "counter",
            &["paykit_request", "paykit_settlements", "paykit_contacts"],
        );
        let record = ActivityRecord::new(ActivitySide::Payer, shop.id());
        for (rate, endpoint, counted) in [
            ("usd", "btc-lightning-bolt11", true),
            ("usd", "usd-ach-account", false),
            ("btc-lightning", "btc-lightning-bolt11", false),
            ("btc-lightning", "btc-bitcoin-p2tr", true),
        ] {
            let request = shop.message(
                &payer,
                "paykit.payment_request",
                vec![],
                object(json!({
                    "amount": {"asset": "btc", "value": "2"}, "proposal_expires_at": null,
                    "payment_reference": "order-2",
                    "conversion": {"type": "fixed", "rates": [{"asset": rate, "value": "3"}]}
                })),
            );
            let proof = payer.message(
                &shop,
                "paykit.payment_proof",
                vec![request.hash()],
                object(json!({
                    "attempt_id": AttemptId::from_bytes([2; 16]).to_text(),
                    "payment_reference": "order-2", "payment_endpoint_identifier": endpoint,
                    "payment_app_id": pubky_dispatch_core::enc::zbase32_encode(&shop.app_id()),
                    "proof": {}
                })),
            );
            let bound = RequestedPayment::bind(&record, &request, &proof, None).unwrap();
            assert_eq!(
                bound.requested_amount().is_some(),
                counted,
                "{rate} {endpoint}"
            );
        }
    }

    #[derive(Clone, Copy)]
    enum TestPeriod {
        FirstFixed,
        LaterFixed,
        SameAsset,
    }

    fn check_receipted_period(
        example: TestPeriod,
        proof_label: &str,
        payment_reference: Option<&str>,
        proof_matches: bool,
    ) {
        use crate::testkit::{object, Party, NOW};
        use paykit_lib::bodies::{PaymentReceipt, PeriodDetails};
        use paykit_lib::periods::{AnchoredRule, PeriodRef, Recurrence, Unit};
        use paykit_lib::records::ActivitySide;
        use serde_json::json;

        let later_destination = !matches!(example, TestPeriod::FirstFixed);
        let same_asset = matches!(example, TestPeriod::SameAsset);
        let payer = Party::new("alice", "wallet", &["paykit_pay", "paykit_contacts"]);
        let shop = Party::new(
            "bob",
            "subscriptions",
            &[
                "paykit_request:subscriptions",
                "paykit_settlements",
                "paykit_contacts",
            ],
        );
        let schedule =
            Recurrence::new(AnchoredRule::new(NOW, 1, Unit::Hour).unwrap(), NOW, None).unwrap();
        let period = PeriodRef::from(schedule.periods(2).unwrap()[usize::from(later_destination)]);
        let mut subscription = object(json!({
            "amount": { "asset": "usd", "value": "1" },
            "payment_reference": "subscription-1", "proposal_expires_at": null,
            "label": "subscriptions", "recurrence": schedule.to_json(),
            "conversion": { "type": "fixed", "rates": [{ "asset": "btc", "value": "2" }] }
        }));
        if same_asset {
            subscription.insert("amount".into(), json!({"asset":"btc", "value":"2"}));
            subscription.remove("conversion");
        }
        if later_destination {
            subscription.insert("per_period_endpoints".into(), json!(true));
            subscription.insert(
                "required_app_id".into(),
                json!(pubky_dispatch_core::enc::zbase32_encode(&shop.app_id())),
            );
            subscription.insert(
                "accepted_payment_endpoint_identifiers".into(),
                json!(["btc-lightning-bolt11"]),
            );
        }
        let request = shop.message(&payer, "paykit.payment_request", vec![], subscription);
        let selected = later_destination.then(|| {
            let details = PeriodDetails {
                billing_period: period,
                payment_endpoints: Some(std::collections::BTreeMap::from([(
                    paykit_lib::PaymentEndpointIdentifier::new("btc-lightning-bolt11").unwrap(),
                    paykit_lib::PaymentEndpointPayload::new("lnbc1period").unwrap(),
                )])),
                rates: None,
                expires_at: period.ends_at,
            }
            .to_body()
            .unwrap();
            shop.message(
                &payer,
                "paykit.payment_period_details",
                vec![request.hash()],
                details,
            )
        });
        let mut references = vec![request.hash()];
        if let Some(detail) = &selected {
            references.push(detail.hash());
        }
        let attempt = AttemptId::from_bytes([3; 16]);
        let mut proof_body = object(json!({
            "attempt_id": attempt.to_text(), "billing_period": period.to_json(),
            "payment_endpoint_identifier": "btc-lightning-bolt11",
            "payment_app_id": pubky_dispatch_core::enc::zbase32_encode(&shop.app_id()),
            "label": proof_label, "proof": {}
        }));
        if let Some(reference) = payment_reference {
            proof_body.insert("payment_reference".into(), json!(reference));
        }
        let proof = payer.message(&shop, "paykit.payment_proof", references, proof_body);
        let transfer = PaymentAmount {
            asset: Asset::new("btc").unwrap(),
            value: Decimal::new("2").unwrap(),
        };
        let body = PaymentReceipt {
            attempt_id: attempt,
            billing_period: Some(period),
            metadata: None,
            payment_reference: None,
        }
        .to_body(2)
        .unwrap();
        let mut parent = ActivityRecord::new(ActivitySide::Payer, shop.id());
        parent.request = Some(request.clone());
        let mut activity = ActivityRecord::new(ActivitySide::Payer, shop.id());
        activity.request_hash = Some(request.hash());
        activity.billing_period = Some(period);
        activity.proof = Some(proof.clone());
        activity.period_details = selected;
        if same_asset {
            // After the journal is gone the method amount equals the signed nominal amount.
            // Validate the request and selected carrier before that equality can classify it.
            let Body::PaymentRequest(spec) = request.body() else {
                unreachable!()
            };
            assert_eq!(spec.amount, transfer);
            assert_eq!(
                RequestedPayment::bind(&activity, &request, &proof, Some(period))
                    .and_then(|payment| payment.requested_amount()),
                proof_matches.then_some(&transfer)
            );
            let selected = activity.period_details.take();
            assert!(RequestedPayment::bind(&activity, &request, &proof, Some(period)).is_none());
            activity.period_details = selected;
        }
        for (scope, allowed) in [
            ("paykit_request:subscriptions", true),
            ("paykit_request", true),
            ("paykit_request:shipping", false),
        ] {
            let counter = Party::new(
                "bob",
                scope,
                &[scope, "paykit_settlements", "paykit_contacts"],
            );
            activity.receipt = Some(counter.message(
                &payer,
                "paykit.payment_receipt",
                vec![proof.hash(), request.hash()],
                body.clone(),
            ));
            if proof_matches {
                assert_eq!(
                    crate::receipts::receipt_binding(&activity, Some(&parent))
                        == crate::receipts::ReceiptBinding::Verified,
                    allowed,
                    "{scope}"
                );
            }
            assert_eq!(
                RequestedPayment::bind(&activity, &request, &proof, Some(period))
                    .is_some_and(|verified| verified.receipted_amount(&activity, &transfer)),
                allowed && proof_matches,
                "{scope}, {proof_label}, {payment_reference:?}"
            );
        }
    }

    #[test]
    fn test_restore_classifies_every_claim_read_for_counting() {
        use super::super::{ClaimShows, ReservationClaim};
        use pubky_dispatch_client::app::ClaimRead;
        use pubky_dispatch_core::claims::{AttemptView, ClaimStatus, ClaimView, Outcome};

        let attempt = AttemptId::from_bytes([4; 16]);
        let obligation = [2; 32];
        let claim = |state| ReservationClaim { obligation, state };
        let failed = ClaimState::Failed { by_owner: false };
        let read = |outcome: Option<Outcome>, rebuilt: bool, divergent: bool| ClaimRead {
            entries: Vec::new(),
            view: ClaimView {
                claim_key: obligation,
                status: ClaimStatus::Settled,
                owner: None,
                attempt_id: None,
                step: 2,
                attempts: outcome
                    .map(|outcome| AttemptView {
                        attempt_id: attempt.to_bytes(),
                        owner: [7; 16],
                        outcome,
                        opened_at: 1002,
                        orphan_after: 60,
                        orphaned: false,
                        possibly_duplicate: false,
                        duplicate: false,
                        resolved_by: Some([9; 16]),
                    })
                    .into_iter()
                    .collect(),
                tombstone: false,
                deadline: None,
                divergent,
                rebuilt,
                next_possibly_duplicate: false,
            },
        };
        // `held`: the outcomes this app holds signed; an open or `unknown` state always
        // verifies, as the real check says.
        let class = |read: Option<&ClaimRead>,
                     openings: &[(ReservationClaim, u64)],
                     held: &[ClaimState]| {
            classify_claim(read, attempt, obligation, openings, |shown, _| {
                matches!(shown.state, ClaimState::Open | ClaimState::Unknown)
                    || held.contains(&shown.state)
            })
        };
        let shows_failed = read(Some(Outcome::Failed), false, false);
        let opened = [(claim(failed), 3)];
        // A lagging read shows the failure while this app holds the later signed `done`.
        assert_eq!(
            class(Some(&shows_failed), &opened, &[failed, ClaimState::Done]),
            ClaimClass::Verified(claim(ClaimState::Done))
        );
        assert_eq!(
            class(Some(&shows_failed), &opened, &[failed]),
            ClaimClass::Verified(claim(failed))
        );
        assert_eq!(
            class(Some(&shows_failed), &[(claim(ClaimState::Open), 3)], &[]),
            ClaimClass::Verified(claim(ClaimState::Open))
        );
        // A stale read still shows the attempt open or `unknown` while this app holds the
        // later signed `done`: the attempt counts paid.
        for stale in [ClaimState::Open, ClaimState::Unknown] {
            assert_eq!(
                class(
                    Some(&read(Some(Outcome::Open), false, false)),
                    &[(claim(stale), 3)],
                    &[ClaimState::Done]
                ),
                ClaimClass::Verified(claim(ClaimState::Done)),
                "{stale:?}"
            );
        }
        // A signed `done` without its opening counts, whether the claim reads or is gone.
        assert_eq!(
            class(Some(&shows_failed), &[], &[ClaimState::Done]),
            ClaimClass::Shown(ClaimShows::SignedDone)
        );
        assert_eq!(
            class(None, &[], &[ClaimState::Done]),
            ClaimClass::Shown(ClaimShows::SignedDone)
        );
        // A `done` only the read shows, without its opening.
        assert_eq!(
            class(Some(&read(Some(Outcome::Done), false, false)), &[], &[]),
            ClaimClass::Shown(ClaimShows::ShownDone)
        );
        // Anything else without a verified opening leaves the recorded failure as it is: a
        // divergent or rebuilt view, or one showing the attempt open, `unknown` or failed.
        for other in [
            read(Some(Outcome::Failed), true, false),
            read(Some(Outcome::Failed), false, true),
            read(None, true, false),
            read(Some(Outcome::Open), false, false),
            read(Some(Outcome::Unknown), false, false),
        ] {
            assert_eq!(
                class(Some(&other), &[], &[]),
                ClaimClass::Shown(ClaimShows::Gone),
                "{:?}",
                other.view
            );
        }
        // The failure the ledger holds, shown without its opening, or nothing at all.
        assert_eq!(
            class(Some(&shows_failed), &opened, &[]),
            ClaimClass::Shown(ClaimShows::Gone)
        );
        assert_eq!(
            class(Some(&read(None, false, false)), &[], &[]),
            ClaimClass::Shown(ClaimShows::Gone)
        );
        assert_eq!(class(None, &[], &[]), ClaimClass::Shown(ClaimShows::Gone));
    }

    #[test]
    fn test_settled_claim_needs_an_exact_previously_accepted_payment() {
        use pubky_dispatch_client::app::ClaimRead;
        use pubky_dispatch_core::claims::{AttemptView, ClaimStatus, ClaimView, Outcome};

        let executor = [7; 16];
        let entry = LedgerEntry {
            obligation: [2; 32],
            attempt_id: AttemptId::from_bytes([4; 16]),
            asset: Asset::new("btc").unwrap(),
            value: Decimal::new("70").unwrap(),
            at: 1000,
            outcome: Some(EntryOutcome::Done),
        };
        let mut read = ClaimRead {
            entries: Vec::new(),
            view: ClaimView {
                claim_key: entry.obligation,
                status: ClaimStatus::Settled,
                owner: None,
                attempt_id: None,
                step: 2,
                attempts: vec![AttemptView {
                    attempt_id: entry.attempt_id.to_bytes(),
                    owner: executor,
                    outcome: Outcome::Done,
                    opened_at: 1002,
                    orphan_after: 60,
                    orphaned: false,
                    possibly_duplicate: false,
                    duplicate: false,
                    resolved_by: Some(executor),
                }],
                tombstone: true,
                deadline: None,
                divergent: false,
                rebuilt: false,
                next_possibly_duplicate: false,
            },
        };
        let matches = |read: &ClaimRead, previous: Option<&LedgerEntry>, current: &LedgerEntry| {
            settled_after_accepted_payment(read, previous, 1004, current, executor)
        };
        assert!(matches(&read, Some(&entry), &entry));
        assert!(!matches(&read, None, &entry));
        let mut different = entry.clone();
        different.value = Decimal::new("30").unwrap();
        assert!(!matches(&read, Some(&entry), &different));
        different = entry.clone();
        different.outcome = None;
        assert!(!matches(&read, Some(&different), &different));
        read.view.attempts[0].duplicate = true;
        assert!(!matches(&read, Some(&entry), &entry));
        read.view.attempts[0].duplicate = false;
        read.view.attempts[0].owner = [8; 16];
        assert!(!matches(&read, Some(&entry), &entry));
        read.view.attempts[0].owner = executor;
        read.view.rebuilt = true;
        assert!(!matches(&read, Some(&entry), &entry));
    }

    #[test]
    fn test_compacted_reservation_uses_its_original_transfer_amount() {
        let asset = Asset::new("btc").unwrap();
        let failed = CompactedFailed {
            obligation: [6; 32],
            attempt_id: AttemptId::from_bytes([5; 16]),
            value: Decimal::new("0.00000002").unwrap(),
        };
        let transferred = PaymentAmount {
            asset: asset.clone(),
            value: failed.value.clone(),
        };
        let nominal = PaymentAmount {
            asset: asset.clone(),
            value: Decimal::new("0.000000015").unwrap(),
        };
        let settled = LedgerEntry {
            obligation: failed.obligation,
            attempt_id: failed.attempt_id,
            value: transferred.value.clone(),
            asset: asset.clone(),
            at: 1_000,
            outcome: Some(EntryOutcome::Done),
        };
        assert!(compacted_transfer_matches(
            settled.obligation,
            &transferred,
            Some(&settled),
            None,
            &asset,
        ));
        assert!(!compacted_transfer_matches(
            settled.obligation,
            &nominal,
            Some(&settled),
            None,
            &asset,
        ));
        assert!(compacted_transfer_matches(
            failed.obligation,
            &transferred,
            None,
            Some(&failed),
            &asset
        ));
        assert!(!compacted_transfer_matches(
            [7; 32],
            &transferred,
            None,
            Some(&failed),
            &asset
        ));
        assert!(!compacted_transfer_matches(
            failed.obligation,
            &nominal,
            None,
            Some(&failed),
            &asset
        ));
        assert!(!compacted_transfer_matches(
            failed.obligation,
            &transferred,
            None,
            Some(&failed),
            &Asset::new("usd").unwrap()
        ));
        assert!(!compacted_transfer_matches(
            failed.obligation,
            &transferred,
            None,
            None,
            &asset
        ));
    }

    #[test]
    fn test_applied_reservation_compacts_old_entries_into_the_exact_totals() {
        let terms = AllowanceTerms::from_json(&serde_json::json!({
            "asset":"btc","lifetime_amount_limit":"10000","period_limits":[],
            "per_payment_amount":null,"active_from":null,"expires_at":null,
            "allowed_payment_endpoint_identifiers":null
        }))
        .unwrap();
        let mut held = Ledger::empty(
            [7; 32],
            AllowanceId::new("4b3fb324-091b-47da-a7ad-46b3a07d0409").unwrap(),
            [8; 32],
        );
        let entry = |n: u128, at, outcome| LedgerEntry {
            obligation: [6; 32],
            attempt_id: AttemptId::from_bytes(n.to_be_bytes()),
            value: Decimal::new("1").unwrap(),
            asset: Asset::new("btc").unwrap(),
            at,
            outcome,
        };
        // These completed within one window, before any entry could move into totals.
        while held.to_json().unwrap().len() < 197_000 {
            for _ in 0..50 {
                let n = held.entries.len() as u128;
                let outcome = if n == 0 {
                    EntryOutcome::Failed
                } else {
                    EntryOutcome::Done
                };
                held.entries.push(entry(n, 1_000, Some(outcome)));
            }
        }
        assert!(held.to_json().unwrap().len() < 256 * 1024 - 4);
        let next = entry(u128::MAX, 100_000_000, None);
        let mut applied =
            super::super::ledger::reserved_ledger(&terms, held.clone(), next.clone()).unwrap();
        assert_eq!(applied.entries, vec![next.clone()]);
        assert_eq!(applied.count, (held.entries.len() - 1) as u64);
        assert_eq!(applied.failed.len(), 1);
        let removed = super::super::compaction::retired_paid(held.clone(), &applied);
        assert_eq!(removed, held.entries[1..]);
        assert_eq!(removed.len() as u64, applied.count);
        assert_eq!(
            removed.iter().map(|e| e.value.scaled()).sum::<u128>(),
            applied.spent.as_ref().unwrap().scaled()
        );
        let failed = &held.entries[0];
        let belongs = super::super::spend::accounts_for_attempt;
        assert!(belongs(
            &held,
            failed.obligation,
            failed.attempt_id.to_bytes()
        ));
        assert!(belongs(
            &applied,
            failed.obligation,
            failed.attempt_id.to_bytes()
        ));
        assert!(!belongs(&applied, [9; 32], failed.attempt_id.to_bytes()));
        assert!(
            matches!(ledger_change(&held, &applied, &terms).unwrap(), Some(LedgerChange::Reservation(e)) if e == &next)
        );
        applied.count += 1;
        assert!(ledger_change(&held, &applied, &terms).unwrap().is_none());
        applied.count -= 1;
        applied.failed.clear();
        assert!(ledger_change(&held, &applied, &terms).unwrap().is_none());
    }

    /// Terms, a ledger with one attempt, and that attempt, for the sighting lookup tests:
    /// `held` is the outcome of the attempt's entry, or `None` for a compacted failure.
    fn sighting_ledger(held: Option<Option<EntryOutcome>>) -> (AllowanceTerms, Ledger, AttemptId) {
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
        match held {
            Some(outcome) => ledger.entries.push(LedgerEntry {
                obligation: [6; 32],
                attempt_id: id,
                value,
                asset: terms.asset.clone(),
                at: 1_000,
                outcome,
            }),
            None => {
                ledger.failed.push(CompactedFailed {
                    obligation: [6; 32],
                    attempt_id: id,
                    value,
                });
                ledger.spent = Some(Decimal::new("0").unwrap());
            }
        }
        (terms, ledger, id)
    }

    /// A sighting of `obligation` from `source`, as an earlier read keeps it.
    fn kept_sighting(
        source: crate::journal::PaidSource,
        obligation: [u8; 32],
    ) -> crate::journal::PaidSeen {
        crate::journal::PaidSeen {
            source,
            obligation,
            first_seen_ms: 1_000,
        }
    }

    /// The sources independent of the method's own proof, which keep a sighting for good.
    const INDEPENDENT: [crate::journal::PaidSource; 3] = [
        crate::journal::PaidSource::SignedDone,
        crate::journal::PaidSource::PaidHistory,
        crate::journal::PaidSource::PayerProof { dated: true },
    ];

    #[test]
    fn test_allowance_claim_read_skips_a_done_entry_already_seen_paid() {
        let (_, ledger, _) = sighting_ledger(Some(Some(EntryOutcome::Done)));
        let entry = &ledger.entries[0];
        for source in INDEPENDENT {
            let seen = kept_sighting(source, entry.obligation);
            assert!(
                skips_claim_read(entry, true, true, Some(&seen)),
                "{source:?}"
            );
            // An attempt the history doesn't list is read as before.
            assert!(
                !skips_claim_read(entry, false, true, Some(&seen)),
                "{source:?}"
            );
        }
    }

    #[test]
    fn test_allowance_claim_read_keeps_an_entry_without_a_done_outcome() {
        for outcome in [None, Some(EntryOutcome::Failed)] {
            let (_, ledger, _) = sighting_ledger(Some(outcome));
            let entry = &ledger.entries[0];
            for source in INDEPENDENT {
                let seen = kept_sighting(source, entry.obligation);
                assert!(
                    !skips_claim_read(entry, true, true, Some(&seen)),
                    "{outcome:?} {source:?}"
                );
            }
        }
    }

    #[test]
    fn test_allowance_claim_read_keeps_a_done_entry_seen_only_by_its_method_proof() {
        use crate::journal::PaidSource;
        let (_, ledger, _) = sighting_ledger(Some(Some(EntryOutcome::Done)));
        let entry = &ledger.entries[0];
        // The method's own proof, and the weak sources a record kept from before holds.
        for source in [
            PaidSource::MethodProof,
            PaidSource::ClaimShowsDone,
            PaidSource::PayerProof { dated: false },
        ] {
            let seen = kept_sighting(source, entry.obligation);
            assert!(
                !skips_claim_read(entry, true, true, Some(&seen)),
                "{source:?}"
            );
        }
        // No sighting at all.
        assert!(!skips_claim_read(entry, true, true, None));
    }

    #[test]
    fn test_allowance_claim_read_keeps_a_sighting_of_another_obligation() {
        let (_, ledger, _) = sighting_ledger(Some(Some(EntryOutcome::Done)));
        let entry = &ledger.entries[0];
        for source in INDEPENDENT {
            let seen = kept_sighting(source, [9; 32]);
            assert!(
                !skips_claim_read(entry, true, true, Some(&seen)),
                "{source:?}"
            );
        }
    }

    #[test]
    fn test_allowance_claim_read_keeps_every_entry_of_a_restored_checkpoint() {
        let (_, ledger, _) = sighting_ledger(Some(Some(EntryOutcome::Done)));
        let entry = &ledger.entries[0];
        for source in INDEPENDENT {
            let seen = kept_sighting(source, entry.obligation);
            assert!(
                !skips_claim_read(entry, true, false, Some(&seen)),
                "{source:?}"
            );
        }
    }

    #[test]
    fn test_sighting_lookup_asks_nothing_of_payments_that_went_through() {
        let (_, mut ledger, _) = sighting_ledger(Some(Some(EntryOutcome::Done)));
        let mut second = ledger.entries[0].clone();
        second.attempt_id = AttemptId::from_bytes([9; 16]);
        ledger.entries.push(second);
        assert!(asked_attempts(&ledger, asks_without_reads).is_empty());
        // Their `done` claims verified, listed paid in the method's history or not.
        for in_history in [false, true] {
            assert!(asked_attempts(&ledger, |entry| {
                asks_after_reads(entry, Some(ClaimState::Done), in_history)
            })
            .is_empty());
        }
        // Gone from the claims and from the history.
        assert!(asked_attempts(&ledger, |entry| asks_after_reads(entry, None, false)).is_empty());
    }

    #[test]
    fn test_sighting_lookup_asks_every_failure_on_both_reads() {
        let failed = ClaimState::Failed { by_owner: false };
        let claims = [
            None,
            Some(failed),
            Some(ClaimState::Open),
            Some(ClaimState::Unknown),
            Some(ClaimState::Done),
        ];
        // A recorded failure and a compacted one are asked on both reads.
        for held in [Some(Some(EntryOutcome::Failed)), None] {
            let (_, ledger, id) = sighting_ledger(held);
            assert_eq!(
                asked_attempts(&ledger, asks_without_reads),
                vec![(id, [6; 32])]
            );
            for claim in claims {
                for in_history in [false, true] {
                    assert_eq!(
                        asked_attempts(&ledger, |entry| asks_after_reads(entry, claim, in_history)),
                        vec![(id, [6; 32])],
                        "{held:?} {claim:?} {in_history}"
                    );
                }
            }
        }
        // An entry with no outcome may read failed once its claim is read.
        let (_, ledger, id) = sighting_ledger(Some(None));
        for claim in claims {
            for in_history in [false, true] {
                assert_eq!(
                    asked_attempts(&ledger, |entry| asks_after_reads(entry, claim, in_history)),
                    vec![(id, [6; 32])],
                    "{claim:?} {in_history}"
                );
            }
        }
    }

    /// For every way an attempt can be held, read and shown, a sighting the lookup doesn't
    /// ask for changes nothing: the read counts, holds and writes the same as if it had been
    /// asked for (Paykit spec 8.3, `failed` releases).
    #[test]
    fn test_sighting_lookup_skips_only_sightings_that_change_nothing() {
        use super::super::{reconciled_usage, ClaimShows, ReservationClaim};
        use crate::rail::{AllowanceHandoff, RailOutcome, RailPaid};
        use paykit_lib::allowances::AttemptEvidence;
        use std::collections::HashSet;

        let failed = ClaimState::Failed { by_owner: false };
        let helds = [
            Some(Some(EntryOutcome::Failed)),
            Some(None),
            Some(Some(EntryOutcome::Done)),
            None,
        ];
        for held in helds {
            let (terms, ledger, id) = sighting_ledger(held);
            let paid = AttemptEvidence {
                paid: true,
                ..Default::default()
            };
            // Without claim reads or the method's history.
            let narrowed: HashMap<_, _> = asked_attempts(&ledger, asks_without_reads)
                .into_iter()
                .map(|(id, _)| (id, paid))
                .collect();
            assert_eq!(
                usage(&terms, &ledger, &HashMap::from([(id, paid)]), 1_000_000).ok(),
                usage(&terms, &ledger, &narrowed, 1_000_000).ok(),
                "{held:?}"
            );
            // With them.
            let claims_of = [
                (None, None),
                (Some(failed), None),
                (Some(ClaimState::Done), None),
                (Some(ClaimState::Open), None),
                (Some(ClaimState::Unknown), None),
                (None, Some(ClaimShows::SignedDone)),
                (None, Some(ClaimShows::ShownDone)),
            ];
            let methods = [
                None,
                Some(RailOutcome::Failed),
                Some(RailOutcome::Pending),
                Some(RailOutcome::Paid(RailPaid {
                    proof: serde_json::Map::new(),
                    paid_at_ms: None,
                })),
            ];
            for (state, shown) in claims_of {
                for method in &methods {
                    for (dated, undated) in [(false, false), (true, false), (false, true)] {
                        let claims: HashMap<_, _> = state
                            .map(|state| {
                                (
                                    id,
                                    ReservationClaim {
                                        obligation: [6; 32],
                                        state,
                                    },
                                )
                            })
                            .into_iter()
                            .collect();
                        let unverified: HashMap<_, _> =
                            shown.map(|shown| (id, shown)).into_iter().collect();
                        let inventory: Vec<_> = method
                            .clone()
                            .map(|outcome| AllowanceHandoff {
                                attempt_id: id,
                                amount: PaymentAmount {
                                    asset: terms.asset.clone(),
                                    value: Decimal::new("70").unwrap(),
                                },
                                outcome,
                            })
                            .into_iter()
                            .collect();
                        let asked: HashSet<_> = asked_attempts(&ledger, |entry| {
                            asks_after_reads(
                                entry,
                                claims.get(&entry.attempt_id).map(|claim| claim.state),
                                inventory
                                    .iter()
                                    .any(|handoff| handoff.attempt_id == entry.attempt_id),
                            )
                        })
                        .into_iter()
                        .map(|(id, _)| id)
                        .collect();
                        let read = |sighted: &HashSet<AttemptId>| {
                            reconciled_usage(
                                inventory.clone(),
                                &terms,
                                &ledger,
                                &claims,
                                &unverified,
                                &mut HashMap::new(),
                                if dated {
                                    HashMap::from([(id, paid)])
                                } else {
                                    HashMap::new()
                                },
                                &if undated {
                                    HashSet::from([id])
                                } else {
                                    HashSet::new()
                                },
                                sighted,
                                1_000_000,
                            )
                            .map(|accounting| {
                                (
                                    accounting.counted,
                                    accounting.writes,
                                    accounting.unclassified,
                                )
                            })
                        };
                        assert_eq!(
                            read(&HashSet::from([id])),
                            read(&asked),
                            "{held:?} {state:?} {shown:?} {method:?} {dated} {undated}"
                        );
                    }
                }
            }
        }
    }
}
