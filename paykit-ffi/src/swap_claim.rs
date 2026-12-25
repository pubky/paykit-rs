//! A swap's claim (`specs/swap/spec.md` Section 6, One driver): before an app broadcasts a
//! claim or a refund of the lockup it takes the claim, and it closes it once the chain settled
//! the spend. The host knows the chain; which attempt is whose, what a restore or a provider
//! loss leaves in doubt, and when an attempt is orphaned come from here.

use crate::swap::{disputed, is_conflict, later, runs_swap};
use crate::swap_requests::{read_now, ReadNow};
use crate::{fixed, NativeWallet, WalletError};
use paykit_lib::AttemptId;
use paykit_sdk::Paykit;
use pubky_dispatch_client::app::{
    AppError, ClaimDoubt, ClaimOp, ClaimRead, LocalWrite, ObligationDeadline, OpBatch,
};
use pubky_dispatch_core::claims::{AttemptView, Basis, ClaimStatus, ClaimView, EntryKind, Outcome};
use pubky_dispatch_core::enc::{b64, pubky_key, unb64};
use pubky_dispatch_core::message::Message;
use swap_protocol::kinds::{uuid_bytes, Contract, Dir};
use swap_protocol::record::SwapRecord;
use swap_protocol::{collection, PROTOCOL};

/// The blocks before a reverse swap's timeout from which no first claim goes out (Section 6,
/// `CLAIM_ABORT_MARGIN`).
const CLAIM_ABORT_MARGIN: u64 = 6;
/// The seconds a block is counted at in `orphan_after`, half the mean, so a fast run of blocks
/// is covered.
const FAST_BLOCK_S: u64 = 300;
/// The least `orphan_after` of a first claim's attempt.
const FIRST_CLAIM_MIN_S: u64 = 1_800;
const CLAIM_MIN_S: u64 = 3_600;
const CLAIM_MAX_S: u64 = 21_600;
const REFUND_S: u64 = 86_400;
/// The tries of one call when another app writes the claim meanwhile.
const ROUNDS: usize = 3;

/// The prefix of [`own_key`].
pub(crate) const OWN_PREFIX: &[u8] = b"claim/";

/// The local key of an attempt this app wrote since its store was last restored:
/// `claim/<attempt_id>`. A restore removes them all, since the app may have broadcast after
/// the backup: such an attempt is uncertain (Dispatch spec 12.4 step 2).
fn own_key(attempt: &[u8; 16]) -> Vec<u8> {
    [OWN_PREFIX, b64(attempt).as_bytes()].concat()
}

/// Who holds a swap's claim.
#[derive(uniffi::Enum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwapClaimState {
    /// Nobody: it can be taken.
    Free,
    /// This app, with its own open attempt. Only then may it broadcast a first claim or a
    /// refund: bitkit-core's `claim_held`.
    Held,
    /// Another own app: broadcast nothing.
    HeldElsewhere,
    /// Another own app that may be lost: its attempt is orphaned, and this app may take over
    /// once the user confirms.
    Orphaned,
    /// Nobody any more: a spend of the lockup was seen with 6 confirmations.
    Settled,
}

/// A swap's claim as [`NativeWallet::swap_read_claim`] reads it.
#[derive(uniffi::Record, Clone, Copy, Debug, PartialEq, Eq)]
pub struct SwapClaimRead {
    /// Who holds it.
    pub state: SwapClaimState,
    /// An attempt that this app can't vouch for may have broadcast a claim: another app's, or
    /// this one's from before a restore. The preimage may be public.
    pub maybe_broadcast: bool,
    /// Such an attempt is from before a provider loss, so the record may lack its `claim_txid`:
    /// a lost claim (`specs/swap/spec.md` Section 6, "Record before revealing"), bitkit-core's
    /// `claim_may_be_lost`. `false` doesn't rule one out on a record in doubt: ask the user.
    pub may_be_lost: bool,
}

/// How [`NativeWallet::swap_take_claim`] ended.
#[derive(uniffi::Enum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwapClaimTaken {
    /// This app holds the claim. Read the record afresh before a first broadcast: none goes
    /// out on a reverse swap that `failed_back`, nor before its `claim_txid` is written.
    Held,
    /// Another own app holds it: broadcast nothing.
    HeldElsewhere,
    /// Nothing is left to claim or refund: the claim or the record shows the lockup spent, the
    /// Lightning payment of a reverse swap failed back, or the invoice of a submarine one was
    /// paid.
    Ended,
    /// Another device, or this one before a restore, may be claiming the swap: ask the user,
    /// then call again with `user_confirmed`.
    NeedsUser,
    /// Too close to a reverse swap's timeout for a first claim: broadcast nothing, and the
    /// Lightning payment fails back.
    TooLate,
}

/// Why a swap's claim is closed.
#[derive(uniffi::Enum, Clone, Debug, PartialEq, Eq)]
pub enum SwapClaimEnd {
    /// A claim or refund of the record's lockup, whoever sent it, has 6 confirmations.
    Spent {
        /// The BLAKE3 hash of that transaction serialized with its witness, 32 bytes:
        /// bitkit-core's `evidence_ref`.
        evidence_ref: Vec<u8>,
        /// This app sent it.
        own: bool,
    },
    /// This app broadcast nothing and will not, as past the abort margin.
    NeverBroadcast,
}

/// How [`NativeWallet::swap_close_claim`] ended.
#[derive(uniffi::Enum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwapClaimClosed {
    /// This app's attempt is over, and with a spend the claim is settled.
    Closed,
    /// No app took the claim before the spend, and after a provider loss the user confirms
    /// before one is recorded: ask, then call again with `user_confirmed`.
    NeedsUser,
    /// The claim stays as it is: another app holds it, or a claim may have been broadcast after
    /// all. Close it with the spend once one has 6 confirmations.
    StaysOpen,
}

#[uniffi::export]
impl NativeWallet {
    /// Read who holds the claim of the swap of `quote_id` with `provider`
    /// (`specs/swap/spec.md` Section 6, "One driver").
    pub async fn swap_read_claim(
        &self,
        provider: String,
        quote_id: String,
    ) -> Result<SwapClaimRead, WalletError> {
        self.with_wallet(move |app| {
            Box::pin(async move {
                let (_, key) = ready(app, &provider, &quote_id).await?;
                let claim = Shown::read(app, key).await?;
                Ok(SwapClaimRead {
                    state: claim.state(),
                    maybe_broadcast: claim.maybe_broadcast,
                    may_be_lost: claim.may_be_lost,
                })
            })
        })
        .await
    }

    /// Take the claim of the swap of `quote_id` with `provider`, before this app broadcasts a
    /// claim or a refund of its lockup (`specs/swap/spec.md` Section 6, "One driver").
    /// A claim this app holds already stays held, so bumping needs no call.
    ///
    /// `tip_height` is the chain's tip. `claim_seen` says that a claim of a reverse swap may be
    /// public for a reason only the host sees: its own store, the mempool or the chain shows
    /// one, the Lightning payment settled, or the user didn't rule out a lost one. It lifts the
    /// abort margin, so set it on nothing less.
    /// `user_confirmed` is the answer to [`SwapClaimTaken::NeedsUser`], asked for this swap.
    ///
    /// Refused with `RetryLater` while the record can't be read and trusted, holds no lockup, or
    /// the wallet's own `identity.json` can't be confirmed, and while the wallet reconciles.
    pub async fn swap_take_claim(
        &self,
        provider: String,
        quote_id: String,
        tip_height: u64,
        claim_seen: bool,
        user_confirmed: bool,
    ) -> Result<SwapClaimTaken, WalletError> {
        self.with_wallet(move |app| {
            Box::pin(async move {
                let (provider, key) = ready(app, &provider, &quote_id).await?;
                for _ in 0..ROUNDS {
                    let swap = record(app, &provider, &quote_id).await?;
                    let claim = Shown::read(app, key).await?;
                    match claim.state() {
                        SwapClaimState::Settled => return Ok(SwapClaimTaken::Ended),
                        _ if ended(&swap) => return Ok(SwapClaimTaken::Ended),
                        SwapClaimState::Held => return Ok(SwapClaimTaken::Held),
                        SwapClaimState::HeldElsewhere => return Ok(SwapClaimTaken::HeldElsewhere),
                        SwapClaimState::Free | SwapClaimState::Orphaned => {}
                    }
                    if !user_confirmed && (claim.doubt.doubtful() || in_doubt(&swap)) {
                        return Ok(SwapClaimTaken::NeedsUser);
                    }
                    let timeout = timeout_height(&swap.record)
                        .ok_or_else(|| later("the swap's record holds no lockup yet"))?;
                    let public = claim_seen
                        || claim.may_be_lost
                        || swap.record.observed.claim_txid.is_some();
                    let left = timeout.saturating_sub(tip_height);
                    let orphan_after =
                        orphan_after_s(swap.record.dir, left, public, claim.maybe_broadcast);
                    let Some(orphan_after) = orphan_after else {
                        return Ok(SwapClaimTaken::TooLate);
                    };
                    let (batch, _) = claim.attempt(orphan_after, user_confirmed, app).await?;
                    if submitted(app, batch).await? {
                        return Ok(SwapClaimTaken::Held);
                    }
                }
                Err(later("another app writes the swap's claim"))
            })
        })
        .await
    }

    /// Close the claim of the swap of `quote_id` with `provider` (`specs/swap/spec.md` Section
    /// 6, `done` and `failed`). For [`SwapClaimEnd::Spent`], check first that the transaction
    /// spends the record's lockup and has 6 confirmations: the claim is final then, for every
    /// own app. `user_confirmed` is the answer to [`SwapClaimClosed::NeedsUser`].
    ///
    /// A claim closed already answers `Closed`, so the call can be repeated.
    pub async fn swap_close_claim(
        &self,
        provider: String,
        quote_id: String,
        end: SwapClaimEnd,
        user_confirmed: bool,
    ) -> Result<SwapClaimClosed, WalletError> {
        let spent = match end {
            SwapClaimEnd::Spent { evidence_ref, own } => {
                Some((fixed::<32>(evidence_ref, "evidence_ref")?, own))
            }
            SwapClaimEnd::NeverBroadcast => None,
        };
        self.with_wallet(move |app| {
            Box::pin(async move {
                let (provider, key) = ready(app, &provider, &quote_id).await?;
                for _ in 0..ROUNDS {
                    let claim = Shown::read(app, key).await?;
                    let state = claim.state();
                    if state == SwapClaimState::Settled {
                        return Ok(SwapClaimClosed::Closed);
                    }
                    let batch = if let Some((evidence, own)) = spent {
                        let (batch, step, attempt) = match claim.settles() {
                            Some(attempt) => (batch(), claim.step(), attempt),
                            None => {
                                let swap = record(app, &provider, &quote_id).await?;
                                if !user_confirmed && (claim.doubt.doubtful() || in_doubt(&swap)) {
                                    return Ok(SwapClaimClosed::NeedsUser);
                                }
                                let (batch, attempt) =
                                    claim.attempt(CLAIM_MIN_S, user_confirmed, app).await?;
                                let step = claim.step().saturating_add(1);
                                (batch, step, (attempt, claim.me))
                            }
                        };
                        let (attempt, owner) = attempt;
                        let basis = if own && owner == claim.me {
                            Basis::Owner
                        } else {
                            Basis::Evidence
                        };
                        batch
                            .op(ClaimOp::done(key, step, attempt, basis, Some(evidence))?.kind())
                            .local(LocalWrite::Delete {
                                key: own_key(&attempt),
                            })
                    } else {
                        let held = match state {
                            SwapClaimState::Free => return Ok(SwapClaimClosed::Closed),
                            SwapClaimState::Held => claim.view().and_then(|view| view.attempt_id),
                            _ => None,
                        };
                        let Some(attempt) = held.filter(|_| claim.vouched) else {
                            return Ok(SwapClaimClosed::StaysOpen);
                        };
                        let swap = record(app, &provider, &quote_id).await?;
                        let public = claim.maybe_broadcast
                            || in_doubt(&swap)
                            || swap.record.observed.claim_txid.is_some();
                        if swap.record.dir == Dir::Reverse && public {
                            return Ok(SwapClaimClosed::StaysOpen);
                        }
                        batch()
                            .op(ClaimOp::failed(key, claim.step(), attempt).kind())
                            .local(LocalWrite::Delete {
                                key: own_key(&attempt),
                            })
                    };
                    if submitted(app, batch).await? {
                        return Ok(SwapClaimClosed::Closed);
                    }
                }
                Err(later("another app writes the swap's claim"))
            })
        })
        .await
    }
}

/// The provider's key and the swap's claim key, once the wallet may read and write it.
async fn ready(
    app: &mut Paykit,
    provider: &str,
    quote_id: &str,
) -> Result<([u8; 32], [u8; 32]), WalletError> {
    app.app_mut().pending_duty_events().await?;
    runs_swap(app)?;
    app.read_first_after_restore().await?;
    let provider = pubky_key(provider).map_err(|_| WalletError::invalid("provider"))?;
    let quote = uuid_bytes(quote_id).ok_or_else(|| WalletError::invalid("quote_id"))?;
    let key = app.app().blind(&collection::claim_input(&provider, &quote));
    Ok((provider, key))
}

async fn record(
    app: &mut Paykit,
    provider: &[u8; 32],
    quote_id: &str,
) -> Result<ReadNow, WalletError> {
    let read = read_now(app, provider, quote_id).await?;
    let (swap, _) = read.ok_or_else(|| later("the swap's record can't be relied on now"))?;
    Ok(swap)
}

fn batch() -> OpBatch {
    OpBatch::for_protocol(PROTOCOL)
}

/// Whether `batch` applied: `false` when another app wrote the claim first.
async fn submitted(app: &mut Paykit, batch: OpBatch) -> Result<bool, WalletError> {
    match app.app_mut().submit_batch(batch).await {
        Ok(_) => Ok(true),
        Err(error) if is_conflict(&error) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// Whether nothing is left to claim or refund, by the record alone: the evidence that outlasts
/// a restore together with a provider loss. A swap that ended `unfunded` isn't, since a lockup
/// can still confirm late, and neither is one ended by the user's word.
fn ended(swap: &ReadNow) -> bool {
    let record = &swap.record;
    let spent =
        swap.is_final() && record.holds_contract() && !record.unfunded && !record.user_resolved;
    let returned_or_paid = match record.dir {
        Dir::Reverse => record.failed_back,
        Dir::Submarine => record.preimage.is_some(),
    };
    spent || returned_or_paid
}

/// Whether what the record lacks proves nothing: another device may have claimed the swap at a
/// lost provider.
fn in_doubt(swap: &ReadNow) -> bool {
    let record = &swap.record;
    let lost = record.uploaded || record.recovered == Some(true) || disputed(record);
    record.compacted.is_none() && (swap.upload || swap.conflicting || lost)
}

/// The lockup's timeout: compaction keeps the lockup, and the contract names it before the owner
/// recorded one.
fn timeout_height(record: &SwapRecord) -> Option<u64> {
    if let Some(lockup) = &record.lockup {
        return Some(lockup.timeout_block_height);
    }
    let json = unb64(&record.contract.as_ref()?.msg).ok()?;
    let message = Message::parse(&json, &[]).ok()?;
    let contract: Contract = serde_json::from_value(message.body.into()).ok()?;
    Some(contract.timeout_block_height)
}

/// An attempt's `orphan_after` with `left` blocks to the timeout (Section 6, `attempt` and "No
/// late first claim"): `None` when it is too late for one. `public` says a claim may be public,
/// `earlier` only that an earlier driver held an attempt, which counts outside the abort margin
/// ("Taking over").
fn orphan_after_s(dir: Dir, left: u64, public: bool, earlier: bool) -> Option<u64> {
    if dir == Dir::Submarine {
        return Some(REFUND_S);
    }
    if public || earlier && left > CLAIM_ABORT_MARGIN {
        return Some(
            left.saturating_mul(FAST_BLOCK_S)
                .clamp(CLAIM_MIN_S, CLAIM_MAX_S),
        );
    }
    let window = left
        .saturating_sub(CLAIM_ABORT_MARGIN)
        .saturating_mul(FAST_BLOCK_S);
    (window >= FIRST_CLAIM_MIN_S).then(|| window.min(CLAIM_MAX_S))
}

/// A claim as read now, with what the wallet keeps of the claims before it.
struct Shown {
    key: [u8; 32],
    me: [u8; 16],
    read: Option<ClaimRead>,
    /// The wallet keeps a proof that a claim of this swap was settled, whatever one started anew
    /// shows (Dispatch spec 6.3).
    settled: bool,
    doubt: ClaimDoubt,
    /// This app wrote the current attempt, and its store wasn't restored since.
    vouched: bool,
    maybe_broadcast: bool,
    may_be_lost: bool,
}

impl Shown {
    async fn read(app: &mut Paykit, key: [u8; 32]) -> Result<Self, WalletError> {
        let me = app.app().app_id();
        let read = app.app_mut().read_claim(&key).await?;
        let kept = app.app().claim_evidence(&key).await?;
        let doubt = app.app().claim_doubt(&key).await?.unwrap_or_default();
        let view = read.as_ref().map(|read| &read.view);
        let settled = |view: &ClaimView| view.status == ClaimStatus::Settled;
        let mut shown = Self {
            key,
            me,
            settled: view.is_some_and(settled) || kept.is_some_and(|kept| settled(&kept.view)),
            vouched: false,
            maybe_broadcast: false,
            may_be_lost: false,
            doubt,
            read: None,
        };
        let attempts = view.map_or(&[][..], |view| &view.attempts);
        // What a provider loss left open is in no entry of the claim at the new provider.
        let written = |id: &[u8; 16]| {
            read.iter().flat_map(|read| &read.entries).any(|entry| {
                entry.entry.attempt_id == *id
                    && matches!(entry.entry.kind, EntryKind::Attempt { .. })
            })
        };
        let earlier = shown.doubt.unknown.iter().chain(&shown.doubt.orphaned);
        let unresolved = attempts.iter().filter(|a| unresolved(a));
        let mut ids: Vec<[u8; 16]> = unresolved
            .map(|a| a.attempt_id)
            .chain(earlier.copied())
            .collect();
        ids.sort_unstable();
        ids.dedup();
        for id in ids {
            let own = app.app().protocol_get(PROTOCOL, &own_key(&id)).await?;
            if own.is_some() {
                shown.vouched |= view.is_some_and(|view| view.attempt_id == Some(id));
            } else {
                shown.maybe_broadcast = true;
                shown.may_be_lost |= !written(&id);
            }
        }
        shown.read = read;
        Ok(shown)
    }

    fn view(&self) -> Option<&ClaimView> {
        self.read.as_ref().map(|read| &read.view)
    }

    fn step(&self) -> u64 {
        self.view().map_or(0, |view| view.step)
    }

    fn state(&self) -> SwapClaimState {
        if self.settled {
            return SwapClaimState::Settled;
        }
        let current = self
            .view()
            .and_then(|view| view.attempt(view.attempt_id.as_ref()?));
        // Orphaned as the service judges it: this app's copy of `identity.json` may not list a
        // device enrolled since.
        match current {
            None => SwapClaimState::Free,
            Some(attempt) if attempt.owner == self.me => SwapClaimState::Held,
            Some(attempt) if attempt.orphaned => SwapClaimState::Orphaned,
            Some(_) => SwapClaimState::HeldElsewhere,
        }
    }

    /// The attempt, with its owner, that a confirmed spend is recorded on: the current one, else
    /// the last that may have broadcast, else the last.
    fn settles(&self) -> Option<([u8; 16], [u8; 16])> {
        let view = self.view()?;
        let current = view.attempt_id.and_then(|id| view.attempt(&id));
        let attempts = &view.attempts;
        current
            .or_else(|| attempts.iter().rfind(|a| unresolved(a)))
            .or(attempts.last())
            .map(|a| (a.attempt_id, a.owner))
    }

    /// The batch of an own attempt on a claim nobody holds, or an orphaned one, which it marks
    /// `unknown` first, and the attempt's ID (Section 6, `attempt`, "Fresh identity first" and
    /// "Taking over").
    async fn attempt(
        &self,
        orphan_after: u64,
        user_confirmed: bool,
        app: &mut Paykit,
    ) -> Result<(OpBatch, [u8; 16]), WalletError> {
        app.app()
            .may_attempt(!user_confirmed)
            .map_err(AppError::from)?;
        app.confirm_own_identity().await?;
        let mut step = self.step();
        let mut batch = batch();
        if let Some(orphan) = self.view().and_then(|view| view.attempt_id) {
            batch = batch.op(ClaimOp::unknown(self.key, step, orphan).kind());
            step = step.saturating_add(1);
        }
        let attempt = AttemptId::generate()
            .map_err(paykit_sdk::PaykitError::from)?
            .to_bytes();
        let batch = batch
            .op(ClaimOp::attempt(self.key, step, attempt, orphan_after, None).kind())
            .obligation_deadline(self.key, ObligationDeadline::NoDeadline)
            .local(LocalWrite::Put {
                key: own_key(&attempt),
                value: Vec::new(),
            });
        Ok((batch, attempt))
    }
}

fn unresolved(attempt: &AttemptView) -> bool {
    matches!(attempt.outcome, Outcome::Open | Outcome::Unknown)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_orphan_after_follows_the_blocks_left() {
        let first = |left| orphan_after_s(Dir::Reverse, left, false, false);
        assert_eq!(first(144), Some(CLAIM_MAX_S));
        assert_eq!(first(30), Some(24 * 300));
        assert_eq!(first(12), Some(1_800));
        assert_eq!(first(11), None);
        assert_eq!(first(0), None);

        let public = |left| orphan_after_s(Dir::Reverse, left, true, false);
        assert_eq!(public(144), Some(CLAIM_MAX_S));
        assert_eq!(public(30), Some(30 * 300));
        assert_eq!(public(0), Some(CLAIM_MIN_S));

        let takeover = |left| orphan_after_s(Dir::Reverse, left, false, true);
        assert_eq!(takeover(7), Some(CLAIM_MIN_S));
        assert_eq!(takeover(6), None);

        assert_eq!(
            orphan_after_s(Dir::Submarine, 0, false, false),
            Some(REFUND_S)
        );
    }
}
