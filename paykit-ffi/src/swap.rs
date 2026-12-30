//! Swap messages and records for a wallet that runs the `swap` protocol
//! (`specs/swap/spec.md`): send a commit or a request with its hold, read what the receive
//! step kept for it, and write the swap's `swap.swaps` record. The host builds the commit and
//! the record's members, checks contracts against the lockup it derives, and drives claims
//! and refunds; these calls sign, record, queue and keep.

use crate::error::{own_failure, SWAP_NOT_FUNDABLE, SWAP_QUOTE_USED, SWAP_RECORD_UNREADABLE};
use crate::swap_payment::fundable;
use crate::swap_requests::{deleted, may_lack};
use crate::wallet::Command;
use crate::{NativeWallet, WalletError};
use paykit_sdk::Paykit;
use pubky_dispatch_client::app::{
    server_time_in, AppError, KeptBatchesLeft, KeptReason, LocalWrite, OpBatch, OutgoingMessage,
    RecordContent, RecordRead, RecordTarget, RecoveryStep, ReplyGrantOnRelease, SharedRecord,
};
use pubky_dispatch_client::error::ClientError;
use pubky_dispatch_core::admission::PeerReason;
use pubky_dispatch_core::enc::{b64, pubky_key, unb64};
use pubky_dispatch_core::http::ErrorCode;
use pubky_dispatch_core::message::{Message, Sender};
use pubky_dispatch_core::ops::{Condition, OpKind};
use pubky_dispatch_core::records::CLOCK_TOLERANCE_MS;
use pubky_dispatch_core::time::parse_rfc3339;
use serde_json::{Map, Value};
use swap_protocol::client::{self, Held, HeldKind, Received, Role};
use swap_protocol::collection;
use swap_protocol::frame::{FrameDoc, MAX_FRAME};
use swap_protocol::kinds::{self, Chained, Commit, Dir, Kind, Quote};
use swap_protocol::record::{
    merge_change, KeptMessage, Observed, PaykitLink, SetOnceConflict, SwapRecord,
};
use swap_protocol::PROTOCOL;

/// How many times a record write rebuilds on a newer version before it gives up.
const WRITE_ROUNDS: usize = 8;

/// Seconds a block takes on average.
const BLOCK_S: u64 = 600;

/// The longest a quote lasts, in seconds (`specs/swap/spec.md` Section 7.1 step 1), from the
/// provider's signed `created_at`: `valid_until` is a time of the provider's clock.
const QUOTE_LIFETIME_S: u64 = 300;

/// Blocks a reverse swap leaves between the lockup's expected confirmation and the last height
/// a first claim is broadcast at, and those that height is before the timeout
/// (`specs/swap/spec.md` Section 5, Timeout and confirmation bounds; Section 7.1, Abort).
const REVERSE_CLAIM_BLOCKS: u64 = 36 + 6;

/// Blocks a submarine swap leaves between the lockup's expected confirmation and its timeout
/// (`specs/swap/spec.md` Section 5, Timeout and confirmation bounds).
const SUBMARINE_BLOCKS: u64 = 102;

/// A swap message these bindings queued.
#[derive(uniffi::Record, Clone, Debug, PartialEq, Eq)]
pub struct SwapSent {
    /// The message hash in lowercase hex, as answers name it in `refs[0]` and the hold
    /// keys it.
    pub hash: String,
    /// The message's `msg_id`.
    pub msg_id: String,
}

/// What a held commit or request is.
#[derive(uniffi::Enum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwapHeldKind {
    /// A `swap.commit`.
    Commit,
    /// A `swap.status_request`.
    StatusRequest,
    /// A `swap.list_request`.
    ListRequest,
}

/// The slot an answer fills: at most one of each per held commit or request.
#[derive(uniffi::Enum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwapRole {
    /// The commit's first contract, alone or in a status. Kept only at the app that wrote
    /// the commit.
    Contract,
    /// The commit's status with the latest acceptance time.
    Status,
    /// A submarine commit's first status carrying a preimage of its `payment_hash`.
    Preimage,
    /// The commit's latest refusal, or the first that shows it made no swap.
    Refusal,
    /// A request's first answer.
    Answer,
}

/// A kept answer.
#[derive(uniffi::Record, Clone, Debug, PartialEq, Eq)]
pub struct SwapAnswer {
    /// The slot it fills.
    pub role: SwapRole,
    /// Its kind's wire name.
    pub kind: String,
    /// The message as the swap's record keeps it: `{"app_id", "sig", "msg", "cert",
    /// "accepted_at"}` JSON (`specs/swap/spec.md` Section 6, "Kept messages").
    pub kept: String,
    /// When the inbox accepted it, service time in Unix milliseconds.
    pub accepted_at_ms: u64,
}

/// A commit or request the wallet holds, with the answers kept for it.
#[derive(uniffi::Record, Clone, Debug, PartialEq, Eq)]
pub struct SwapHeld {
    /// The commit's or request's hash in lowercase hex.
    pub hash: String,
    /// What it is.
    pub kind: SwapHeldKind,
    /// The provider it went to, as a Pubky ID.
    pub provider: String,
    /// Another own app wrote the commit: its contract is that app's to record.
    pub other_app: bool,
    /// A request as kept before it was sent, `{"app_id", "sig", "msg", "cert",
    /// "accepted_at"}` JSON with `accepted_at` null: a `not_found` refusal to a
    /// `swap.status_request` goes into the record's `refusal` with it as `request`
    /// (`specs/swap/spec.md` Section 6, `refusal`). `None` for a commit, which its record
    /// keeps.
    pub kept: Option<String>,
    /// The answers kept for it, each slot once.
    pub answers: Vec<SwapAnswer>,
}

/// A `swap.swaps` record as the wallet holds it.
#[derive(uniffi::Record, Clone, Debug, PartialEq, Eq)]
pub struct SwapRecordRead {
    /// The provider, as a Pubky ID.
    pub provider: String,
    /// The quote.
    pub quote_id: String,
    /// The record's JSON.
    pub json: String,
    /// The current write is by a removed app and nothing dates it (Dispatch spec 12.2 step
    /// 3): no automatic step relies on it.
    pub doubtful: bool,
    /// The Dispatch's current write is one the app didn't take yet: `json` is the write it
    /// trusts, and [`NativeWallet::swap_write_record`] waits until that write is taken or
    /// replaced (Dispatch spec 8.2).
    pub not_taken: bool,
    /// The Dispatch's current write is one the app refused: `json` is the write it trusts,
    /// and the next write replaces the refused one (Dispatch spec 8.2).
    pub flagged: bool,
    /// The current write is an upload after a provider loss, or a copy not read at the new
    /// Dispatch since one, that no write has replaced yet: its missing members prove nothing
    /// (`specs/swap/spec.md` Section 6, `uploaded`).
    pub upload_current: bool,
    /// Uploads after a provider loss conflict with the current write (Dispatch spec 12.6
    /// step 3): its missing members prove nothing.
    pub divergent: bool,
    /// The service time [`NativeWallet::swap_read_record`] read the record at, in Unix
    /// milliseconds, for the deadlines here: none passed by then that was still open when the
    /// record was served (Dispatch spec 10.1). `None` from [`NativeWallet::swap_records`],
    /// which reads nothing.
    pub service_time_ms: Option<u64>,
}

/// The `swap.swaps` records the wallet holds.
#[derive(uniffi::Record, Clone, Debug, PartialEq, Eq)]
pub struct SwapRecords {
    /// Each record it can read.
    pub records: Vec<SwapRecordRead>,
    /// These are all of them as of the last `receive`: it read the feed to its end since the
    /// wallet was loaded, took every record it told of, and none is left out as one the wallet
    /// can't open or parse yet. After a provider loss, this app's own upload is over as well;
    /// what another own app hasn't uploaded yet can't be known here.
    ///
    /// An answer that isn't complete may make the next `receive` list the records anew:
    /// receive, then ask again. While `false`, a payment attempt that no record names may still
    /// be a swap's (`specs/v0.2/capabilities-and-routing.md` Section 4.2 item 5).
    pub complete: bool,
    /// The payment attempts this wallet made a commit for that no record here names: its
    /// write may still land, or its record was lost with its provider. One rebuilt from the
    /// provider's listing names no attempt. After a provider loss it names each attempt opened
    /// for a swap that a restore brought back too, since a commit made after the backup can't
    /// be ruled out, but none that had ended before the backup with nothing started. Each may be
    /// a funded swap's whatever `complete` says, so its payment isn't known now; no other
    /// attempt is held up by it.
    pub unrecorded_attempts: Vec<String>,
}

/// How a record write ended.
#[derive(uniffi::Enum, Clone, Debug, PartialEq, Eq)]
pub enum SwapWrite {
    /// The write committed; the record now holds `json`.
    Written {
        /// The record as written.
        json: String,
    },
    /// The write's time fence closed: the Dispatch refused it with no newer record, so the
    /// deadline it guarded has passed by the Dispatch's clock (`specs/swap/spec.md` Section
    /// 6). Fund nothing on it.
    FenceClosed,
    /// The write would change a member set once: stop acting on the swap and tell the user.
    Conflict {
        /// The member.
        member: String,
    },
    /// The record is an upload after a provider loss with no contract, and the write changes
    /// `member`, which only recovery may write first: nothing was written. Until the contract
    /// is written with `recovered: true`, the record takes only `user_resolved: true`, and
    /// after that `final_at`; a refusal never goes into it (`specs/swap/spec.md` Section 6,
    /// "Several devices"). Keep the change in the app's own store and write it once the
    /// record holds a contract.
    AwaitsRecovery {
        /// The member.
        member: String,
    },
}

#[uniffi::export]
impl NativeWallet {
    /// Commit to a quote (`specs/swap/spec.md` Sections 6 and 9.1). `body` is the
    /// `swap.commit` body as JSON, and `record` the swap's `swap.swaps` record without its
    /// commit, its `quote` the quote frame without `invite`. The bindings sign the commit,
    /// keep it in the record with `accepted_at` null, write the record, and only once that
    /// write committed queue the same signed message, holding it in the same store commit so
    /// its answers are kept. `invite_code` is the provider's code on first contact.
    ///
    /// Refused as invalid input for a body or record that doesn't fit the quote, and for a
    /// record whose quote [`Self::swap_quote`] wouldn't answer: one that has ended, that lasts
    /// more than 300 seconds from its `created_at` or was signed more than 5 minutes from the
    /// service's time, or whose timeout, confirmations or `fund_within_secs` are out of bounds
    /// (Section 5); with `dispatch_client_hold` while the wallet reconciles
    /// (`specs/swap/spec.md` Section 9.3); with `swap_quote_used` when a record for the quote
    /// exists already, since only one commit goes to a quote; with `counterparty_blocked` for a
    /// provider the user blocked; and with `RetryLater` (`read_again`) while the wallet can't
    /// read whether they did.
    ///
    /// A commit repeated after its answer was lost isn't refused because its quote has ended
    /// since: it is `swap_quote_used` once the record holds the commit, and `RetryLater` while
    /// its write may still land. The write of one that pays no attempt is sent again first, and
    /// `RetryLater` comes while a write of any earlier call can't be sent now.
    ///
    /// A record whose `paykit.attempt_id` names the Paykit attempt the swap pays is refused as
    /// invalid input unless [`Self::swap_open_payment`] opened that attempt for this quote and
    /// it still waits, `paykit.claim_key` is that attempt's, and, on a reverse swap,
    /// `paykit.pay_to` pays the payee its exact amount.
    pub async fn swap_commit(
        &self,
        provider: String,
        body: String,
        record: String,
        invite_code: Option<String>,
    ) -> Result<SwapSent, WalletError> {
        self.with_wallet(move |app| {
            Box::pin(async move {
                // Reload what a failed commit may have left stale before reading the mode.
                app.app_mut().pending_duty_events().await?;
                runs_swap(app)?;
                if app.app().reconcile_mode() {
                    return Err(reconciling());
                }
                app.read_first_after_restore().await?;
                let provider = other_identity(app, &provider)?;
                // Its batch writes the grant at once, so a block made on another own app must
                // be known first.
                match app.counterparty_blocked_now(&provider).await? {
                    Some(false) => {}
                    Some(true) => return Err(provider_blocked()),
                    None => {
                        return Err(paykit_sdk::PaykitError::from(paykit_sdk::Refusal::NotNow(
                            paykit_sdk::NotNowReason::ReadAgain(
                                "the wallet's copy of the deny list isn't known now",
                            ),
                        ))
                        .into())
                    }
                }
                let body: Map<String, Value> =
                    serde_json::from_str(&body).map_err(|_| WalletError::invalid("body"))?;
                kinds::check_body(Kind::Commit, &body, 0)
                    .map_err(|_| WalletError::invalid("body"))?;
                let commit: Commit = serde_json::from_value(Value::Object(body.clone()))
                    .map_err(|_| WalletError::invalid("body"))?;
                commit.check().map_err(|_| WalletError::invalid("body"))?;
                let mut record = parse_record(&record)?;
                // A record before its commit holds the quote and nothing that follows it
                // (Section 6).
                if record.v != 1
                    || record.commit.is_some()
                    || record.contract.is_some()
                    || record.compacted.is_some()
                    || record.final_at.is_some()
                    || record.refusal.is_some()
                    || record.recovered.is_some()
                    || record.swap_id.is_some()
                    || record.lockup.is_some()
                    || record.preimage.is_some()
                    || record.state.is_some()
                    || record.detail.is_some()
                    || record.state_at.is_some()
                    || record.observed != Default::default()
                    || record.funding_started
                    || record.unfunded
                    || record.timed_out
                    || record.failed_back
                    || record.user_resolved
                    || record.uploaded
                    || disputed(&record)
                    || !record
                        .quote_checked_at
                        .as_deref()
                        .is_some_and(|at| parse_rfc3339(at).is_ok())
                    || pubky_key(&record.provider).ok() != Some(provider)
                    || record.quote_id != commit.quote_id
                    || record.owner_ref != commit.owner_ref
                    || commit.dir() != Some(record.dir)
                {
                    return Err(WalletError::invalid("record"));
                }
                let (quote, created_at) = record
                    .quote
                    .as_deref()
                    .and_then(signed_quote)
                    .ok_or_else(|| WalletError::invalid("record"))?;
                let target = target(&provider, &record.quote_id)?;
                let mut message = OutgoingMessage::new(provider, "swap.commit", body);
                message.refs = vec![quote.hash];
                if let Some(code) = &invite_code {
                    pubky_dispatch_core::ident::invite_code_hash(code)
                        .map_err(|_| WalletError::invalid("invite_code"))?;
                }
                message.invite_code = invite_code;
                let signed = app.app().sign_message(message)?;
                let chained = Chained::<Commit>::parse(signed.plaintext().json())
                    .map_err(|_| WalletError::invalid("body"))?;
                kinds::check_commit(&chained, &quote).map_err(|_| WalletError::invalid("body"))?;
                record.commit = Some(own_kept(app, signed.plaintext())?);
                // One commit per quote: any record for it, one this app can't open included,
                // means one was made already.
                if has_record(app, &target).await? {
                    return Err(own_failure(SWAP_QUOTE_USED));
                }
                let marker = crate::swap_payment::commit_marker(app, &record, &quote).await?;
                // Only a new commit needs a quote to take: one made before keeps its answer.
                let now_ms = crate::swap_payment::service_time(app)?;
                if !takes_quote(&quote.body, created_at, now_ms) {
                    // One that pays no attempt has no mark here while its batch is kept, so
                    // the batch goes first and the record tells, once no write is left to send.
                    let waits = writes_wait(app).await?;
                    if has_record(app, &target).await? {
                        return Err(own_failure(SWAP_QUOTE_USED));
                    }
                    return Err(if waits {
                        later(EARLIER_WRITE_WAITS)
                    } else {
                        WalletError::invalid("quote")
                    });
                }
                if let Some(attempt) = &marker {
                    crate::swap_payment::free_marker(app, attempt).await?;
                }
                let value =
                    serde_json::to_vec(&record).map_err(|_| WalletError::invalid("record"))?;
                let hold = client::hold(&chained.hash, &Held::commit(&chained.body, &provider))
                    .map_err(|_| WalletError::invalid("body"))?;
                // The record, the hold and the commit go in one batch: the commit is queued
                // only once the record holds it (Section 6, "Written before sending").
                let write = app
                    .app_mut()
                    .record_op(&target, Some(&value), Vec::new())
                    .await?;
                let msg_id = signed.msg_id().to_owned();
                // The reply grant goes with every commit: a wallet without `lists.read` can't
                // see whether another own app pruned it (Section 4.4, "Reply grant every time").
                let mut batch = OpBatch::for_protocol(PROTOCOL)
                    .op(OpKind::AllowPut {
                        pubky: provider,
                        reason: PeerReason::Reply,
                    })
                    .entry(write)
                    .local(hold)
                    .queue(signed);
                // Names the batch while it may still land, so the attempt it pays isn't failed
                // meanwhile.
                if let Some(attempt) = marker {
                    for write in crate::swap_payment::landed(&attempt, &chained.hash) {
                        batch = batch.local(write);
                    }
                    batch = batch.keep_id_at(crate::swap_payment::marker_key(&attempt));
                }
                let submitted = app.app_mut().submit_batch(batch).await;
                // Its grant is in that batch: the outbox adds none later, when the user may
                // have blocked the provider. A batch kept unanswered still sends the commit.
                let queued = !matches!(&submitted, Err(error) if error.kept_batch().is_none());
                let released = !queued
                    || app
                        .app_mut()
                        .release_message(PROTOCOL, &msg_id, ReplyGrantOnRelease::Withheld)
                        .await
                        .is_ok();
                // The commit is queued also when that failed, which the next flush makes good
                // before it sends anything.
                if submitted.is_err() || !released {
                    crate::swap_requests::recover_queued(app).await;
                }
                submitted?;
                Ok(SwapSent {
                    hash: hex(&chained.hash),
                    msg_id,
                })
            })
        })
        .await
    }

    /// Ask `provider` for the state of the swap of `quote_id` (`swap.status_request`,
    /// `specs/swap/spec.md` Section 9.1), holding the request so its answer is kept.
    ///
    /// The request is queued, also offline: the next [`Self::flush`] writes the reply grant
    /// that lets the provider answer, then sends it (Section 4.4). While the wallet
    /// reconciles after a restore, the grant is written only when the swap's record, read
    /// then, shows it still needs the provider (Section 9.3). Refused with
    /// `counterparty_blocked` for a provider the user blocked; one blocked before the request
    /// was delivered keeps it waiting.
    pub async fn swap_request_status(
        &self,
        provider: String,
        quote_id: String,
    ) -> Result<SwapSent, WalletError> {
        let mut body = Map::new();
        body.insert("quote_id".into(), Value::String(quote_id));
        self.swap_request(
            provider,
            "swap.status_request",
            body,
            Held::status_request,
            false,
        )
        .await
    }

    /// Ask `provider` for a page of the swaps it holds for this identity (`swap.list_request`,
    /// `specs/swap/spec.md` Section 9.3), from after the swap `after`, at most `limit` of
    /// them, holding the request so its answer is kept. Queued as [`Self::swap_request_status`]
    /// queues.
    ///
    /// `user_chose` says the user chose to ask this provider. It decides only for a request made
    /// while the wallet reconciles after a restore, also once reconcile mode is over: only that
    /// choice, or a record that still needs the provider, has the reply grant written, since the
    /// user may have removed the provider after the backup.
    pub async fn swap_request_list(
        &self,
        provider: String,
        after: Option<String>,
        limit: Option<u64>,
        user_chose: bool,
    ) -> Result<SwapSent, WalletError> {
        let mut body = Map::new();
        if let Some(after) = after {
            body.insert("after".into(), Value::String(after));
        }
        if let Some(limit) = limit {
            body.insert("limit".into(), Value::from(limit));
        }
        self.swap_request(
            provider,
            "swap.list_request",
            body,
            Held::list_request,
            user_chose,
        )
        .await
    }

    /// The commits and requests the wallet holds, each with the answers the receive step kept
    /// for it (`specs/swap/spec.md` Section 6, "What the owner keeps from its inbox"). A slot
    /// the host has taken is left out.
    pub async fn swap_held(&self) -> Result<Vec<SwapHeld>, WalletError> {
        self.read_wallet(move |app| {
            Box::pin(async move {
                app.app_mut().pending_duty_events().await?;
                runs_swap(app)?;
                let swap = app.app();
                let mut out = Vec::new();
                for (key, value) in swap.protocol_scan(PROTOCOL, client::HELD_PREFIX).await? {
                    let Some(hash) = key
                        .get(client::HELD_PREFIX.len()..)
                        .and_then(|h| std::str::from_utf8(h).ok())
                        .and_then(unhex)
                    else {
                        continue;
                    };
                    // A released slot is deleted, never emptied: an empty one is corrupt.
                    let held = serde_json::from_slice::<Held>(&value).map_err(|_| corrupt())?;
                    let kept = match swap.protocol_get(PROTOCOL, &sent_key(&hash)).await? {
                        Some(value) => {
                            let kept = serde_json::from_slice::<KeptMessage>(&value)
                                .map_err(|_| corrupt())?;
                            Some(
                                serde_json::to_string(&kept)
                                    .map_err(|_| WalletError::invalid("kept"))?,
                            )
                        }
                        None => None,
                    };
                    let prefix = client::answer_prefix(&hash);
                    let mut answers = Vec::new();
                    for (key, value) in swap.protocol_scan(PROTOCOL, &prefix).await? {
                        // A taken slot is empty.
                        if value.is_empty() {
                            continue;
                        }
                        let role = key.get(prefix.len()..).and_then(role_of);
                        let received =
                            serde_json::from_slice::<Received>(&value).map_err(|_| corrupt())?;
                        if let Some(role) = role {
                            answers.push(SwapAnswer {
                                role,
                                kind: received.kind,
                                kept: serde_json::to_string(&received.kept)
                                    .map_err(|_| WalletError::invalid("kept"))?,
                                accepted_at_ms: received.accepted_at_ms,
                            });
                        }
                    }
                    out.push(SwapHeld {
                        hash: hex(&hash),
                        kind: match held.kind {
                            HeldKind::Commit => SwapHeldKind::Commit,
                            HeldKind::StatusRequest => SwapHeldKind::StatusRequest,
                            HeldKind::ListRequest => SwapHeldKind::ListRequest,
                        },
                        provider: unb64(&held.provider)
                            .ok()
                            .and_then(|key| <[u8; 32]>::try_from(key).ok())
                            .map(|p| pubky_dispatch_core::enc::pubky_id(&p))
                            .ok_or_else(corrupt)?,
                        other_app: held.other_app,
                        kept,
                        answers,
                    });
                }
                Ok(out)
            })
        })
        .await
    }

    /// Empty the slot `role` of the held `hash`, once the host has written its answer into
    /// the swap's record or no longer needs it. The latest status and the commit's refusal are
    /// replaced in their slots, so only [`Self::swap_release`] empties them.
    pub async fn swap_take(&self, hash: String, role: SwapRole) -> Result<(), WalletError> {
        let hash = unhex(&hash).ok_or_else(|| WalletError::invalid("hash"))?;
        let role = match role {
            SwapRole::Contract => Role::Contract,
            SwapRole::Status | SwapRole::Refusal => return Err(WalletError::invalid("role")),
            SwapRole::Preimage => Role::Preimage,
            SwapRole::Answer => Role::Answer,
        };
        self.swap_local(hash, vec![client::take(&hash, role)]).await
    }

    /// Forget the held commit or request `hash`, the request as kept and every answer kept
    /// for it: later answers to it are consumed with no effect. A request still queued is
    /// withdrawn.
    pub async fn swap_release(&self, hash: String) -> Result<(), WalletError> {
        let hash = unhex(&hash).ok_or_else(|| WalletError::invalid("hash"))?;
        self.read_wallet(move |app| {
            Box::pin(async move {
                app.app_mut().pending_duty_events().await?;
                runs_swap(app)?;
                Ok(crate::swap_requests::withdraw(app, &hash).await?)
            })
        })
        .await
    }

    /// Every `swap.swaps` record the wallet holds, without reading the Dispatch.
    /// A record it can't open or parse yet is left out, and the answer isn't
    /// [`SwapRecords::complete`]; [`Self::swap_read_record`] refuses such a record, with
    /// `RetryLater` while it can't be opened yet.
    pub async fn swap_records(&self) -> Result<SwapRecords, WalletError> {
        self.read_wallet(move |app| {
            Box::pin(async move {
                app.app_mut().pending_duty_events().await?;
                runs_swap(app)?;
                let records = app.app().records_of(collection::SWAPS).await?;
                let uploading = app
                    .app()
                    .recovery_info()
                    .await?
                    .is_some_and(|loss| loss.step <= RecoveryStep::Upload);
                let current = app
                    .collection_as_of_last_read(&collection::collection())
                    .await?;
                let mut complete =
                    !uploading && current.is_some_and(|now| now.uncertain_keys.is_empty());
                let mut out = Vec::new();
                for record in &records {
                    let read = record_read_of(app, record).await?;
                    complete &= read.is_some() || deleted(record);
                    out.extend(read);
                }
                let parsed: Vec<_> = out
                    .iter()
                    .filter_map(|read| known_record(read.json.as_bytes()))
                    .collect();
                let unrecorded_attempts =
                    crate::swap_payment::unrecorded_attempts(app, &parsed).await?;
                Ok(SwapRecords {
                    records: out,
                    complete,
                    unrecorded_attempts,
                })
            })
        })
        .await
    }

    /// Read the record of the swap of `quote_id` with `provider` from the Dispatch: `None`
    /// when it holds none.
    pub async fn swap_read_record(
        &self,
        provider: String,
        quote_id: String,
    ) -> Result<Option<SwapRecordRead>, WalletError> {
        self.with_wallet(move |app| {
            Box::pin(async move {
                app.app_mut().pending_duty_events().await?;
                runs_swap(app)?;
                let provider =
                    pubky_key(&provider).map_err(|_| WalletError::invalid("provider"))?;
                let target = target(&provider, &quote_id)?;
                let (held, at_ms) = fresh_at(app, &target).await?;
                match held {
                    Some(held) => {
                        if stored_record(&held)?.is_none() && !deleted(&held) {
                            return Err(later("the record's deletion can't be relied on now"));
                        }
                        let read = record_read_of(app, &held).await?;
                        Ok(read.map(|mut read| {
                            read.service_time_ms = at_ms;
                            read
                        }))
                    }
                    None => Ok(None),
                }
            })
        })
        .await
    }

    /// Write `mine`, the swap's record with the host's change, built on the version `read`
    /// it read (`None` when it built `mine` fresh). The bindings read the record from the
    /// Dispatch first and write on that version, keeping `mine` to the swap rules
    /// (`specs/swap/spec.md` Section 6, "Several devices") whatever version it was built on:
    /// merged into a newer one, where a status `mine` only carries over from `read` is no
    /// new status, and on the current one too, where a cleared flag or set-once member, a
    /// changed `final_at` or a timeout pair the rules refuse stays as stored. On
    /// `409 conflict` they merge into what the Dispatch holds and write again. `Written`
    /// returns the record as written: compare it with the change rather than take the
    /// change as applied.
    /// An upload after a provider loss with no contract takes only recovery's writes
    /// ([`SwapWrite::AwaitsRecovery`]).
    ///
    /// A write over conflicting copies removes the others, so it marks the record `disputed`
    /// and `uploaded`, and takes back its `final_at` and the user's mark that the swap pays no
    /// Paykit request (Section 6, `disputed`): a removed copy may have shown a funding, a claim
    /// or a payment. Any write that goes through does that, an unchanged one included; one that
    /// answers [`SwapWrite::AwaitsRecovery`] leaves the copies. The bindings keep the mark:
    /// the host can't clear it, and sets it only on a record it rebuilds, with no `read`
    /// (Section 9.2), which then loses `final_at` and that user's mark too, also where another
    /// device wrote the record meanwhile. The bindings set it themselves on a record written
    /// where the Dispatch holds none, with no contract and no refusal that shows its end. A
    /// disputed record is never compacted (invalid input), and the host sets its `final_at` only
    /// on evidence of payment, a claim or refund with 6 confirmations, or `user_resolved`. A
    /// compacted copy is final whatever the others show: the current one stays as it is, and one
    /// the host read before, as `read`, or rebuilds with none replaces a disputed, uploaded or
    /// rebuilt record whole. Both only gain the txids and the preimage of the other.
    ///
    /// The bindings fence the two writes a deadline guards (`server_time_in`, Dispatch wire
    /// 6.3), so the host can't forget to: the first contract, unless recovered, ends at the
    /// quote's `valid_until`, and the first funding evidence (`funding_started` on a reverse
    /// swap, `observed.funding_txid` on a submarine one) at the contract's funding deadline.
    /// Funding evidence without a contract is invalid input, and so is the first one of a swap
    /// that pays a Paykit attempt, which only [`Self::swap_fund_payment`] writes. Nobody funds
    /// a recovered contract, so `funding_started` is refused on a recovered or uploaded record,
    /// except on one the host rebuilds, with no `read`: it keeps what the other store holds.
    ///
    /// `recovered` is written with the contract and never after it: `true` exactly for a contract
    /// rebuilt where the Dispatch holds no record, which sets `uploaded` too, or recovered over a
    /// record a provider loss may have overtaken or the user resolved. Anything else is invalid
    /// input.
    pub async fn swap_write_record(
        &self,
        read: Option<String>,
        mine: String,
    ) -> Result<SwapWrite, WalletError> {
        self.with_wallet(move |app| {
            Box::pin(async move {
                app.app_mut().pending_duty_events().await?;
                runs_swap(app)?;
                app.read_first_after_restore().await?;
                let read = read.as_deref().map(parse_record).transpose()?;
                write_record(app, read, parse_record(&mine)?, false).await
            })
        })
        .await
    }
}

/// Write `mine`, built on `read`, by the rules of [`NativeWallet::swap_write_record`]; with
/// `funds`, for the call that funds the Paykit attempt the swap pays.
pub(crate) async fn write_record(
    app: &mut Paykit,
    mut read: Option<SwapRecord>,
    mut mine: SwapRecord,
    funds: bool,
) -> Result<SwapWrite, WalletError> {
    if mine.v != 1
        || read
            .as_ref()
            .is_some_and(|read| read.provider != mine.provider || read.quote_id != mine.quote_id)
    {
        return Err(WalletError::invalid("record"));
    }
    let provider = pubky_key(&mine.provider).map_err(|_| WalletError::invalid("record"))?;
    let target = target(&provider, &mine.quote_id)?;
    // A compacted copy the host read before or rebuilds, not a compaction it makes now.
    let holds_compacted = mine.compacted.is_some()
        && read
            .as_ref()
            .is_none_or(|read| read.compacted == mine.compacted);
    // One read before is final as it was: the host adds only what was seen since.
    if let Some(read) = read.as_ref().filter(|_| holds_compacted) {
        let seen = match merged(Some(read), read, &mine) {
            Ok(seen) => own_change(seen, &mine, read),
            Err(SetOnceConflict(member)) => {
                return Ok(SwapWrite::Conflict {
                    member: member.into(),
                })
            }
        };
        mine = SwapRecord {
            observed: seen.observed,
            preimage: seen.preimage,
            ..read.clone()
        };
    }
    let was_uploaded = mine.uploaded || read.as_ref().is_some_and(|read| read.uploaded);
    // Rebuilt from another store, whose copies may have shown more (Section 9.2). A record
    // another device wrote meanwhile takes the mark too.
    let rebuilds = read.is_none();
    let mut rebuilds_disputed = rebuilds && disputed(&mine);
    // Its contract is the recovery that a record with none waits for, and comes with all the
    // other store holds.
    let rebuilds_contract = rebuilds && mine.contract.is_some() && mine.recovered == Some(true);
    // Conflicting copies an earlier round saw: another device's write may have dropped them
    // meanwhile without the mark.
    let mut saw_copies = false;
    let mut last = None;
    for _ in 0..WRITE_ROUNDS {
        let held = fresh(app, &target).await?;
        // A newer write the app hasn't taken yet is never written over unseen
        // (Dispatch spec 8.2): the write waits until it is taken or replaced.
        if held.as_ref().is_some_and(|held| held.not_taken) {
            return Err(later("a newer write waits to be taken"));
        }
        let stored = held.as_ref().map(stored_record).transpose()?.flatten();
        if stored.is_none() && held.as_ref().is_some_and(|held| !deleted(held)) {
            return Err(later("the record's deletion can't be relied on now"));
        }
        // A write over an upload after a provider loss sets `uploaded`, so the
        // record still shows it once live again; merged as over an uploaded
        // record, whose missing members prove nothing (Section 6, `uploaded`).
        // So is one over conflicting copies: they are gone once it lands, also where the
        // current one is a live write. A compacted copy proves its end by itself.
        let compacted = stored.as_ref().is_some_and(|s| s.compacted.is_some());
        if funds && compacted {
            return Err(own_failure(SWAP_NOT_FUNDABLE));
        }
        saw_copies |= held.as_ref().is_some_and(may_lack);
        let settles = !compacted && stored.is_some() && (rebuilds_disputed || saw_copies);
        let over_upload = match &held {
            Some(held) => settles || !compacted && upload_current(app, held).await?,
            None => false,
        };
        let marked = settles || stored.as_ref().is_some_and(disputed);
        // The host can't claim an upload, which would lift the fences of a live record.
        mine.uploaded = over_upload
            || stored
                .as_ref()
                .is_some_and(|s| s.uploaded || rebuilds_contract && !s.holds_contract());
        // A timeout pair the upload carries is no longer final, the swap may have
        // been funded or claimed after all: the merge applies that, keeping the
        // stored messages.
        let carries_pair = over_upload
            && stored
                .as_ref()
                .is_some_and(|s| s.unfunded && s.timed_out && !s.uploaded);
        let merges = stored != read || carries_pair;
        let lacks =
            |s: &SwapRecord| marked || over_upload || s.uploaded || s.recovered == Some(true);
        // A merge of an earlier round may have dropped the compaction as stale.
        let holds_compacted = holds_compacted && mine.compacted.is_some();
        // One rebuilt from another store is final as it is too (Section 9.2).
        let rebuilds_compacted = holds_compacted && stored.is_none();
        let replaces = holds_compacted && !compacted && stored.as_ref().is_some_and(lacks);
        if marked && mine.compacted.is_some() && !replaces {
            return Err(WalletError::invalid("compacted"));
        }
        if let Some(stored) = stored.as_ref().filter(|_| replaces) {
            if let Some(member) = replace_whole(stored, &mut mine, was_uploaded) {
                return Ok(SwapWrite::Conflict {
                    member: member.into(),
                });
            }
        } else if let Some(stored) = stored
            .as_ref()
            .filter(|_| compacted && (rebuilds || mine.compacted.is_none()))
        {
            // The stored copy is final: it only gains what this one, older or rebuilt, holds.
            let mut kept = stored.clone();
            if let Some(member) = replace_whole(&mine, &mut kept, stored.uploaded) {
                return Ok(SwapWrite::Conflict {
                    member: member.into(),
                });
            }
            mine = kept;
        } else if let Some(stored) = &stored {
            // The contract stands as another device recorded it.
            if rebuilds && stored.holds_contract() && mine.recovered == Some(true) {
                mine.recovered = stored.recovered;
            }
            if rebuilds {
                keep_as_stored(stored, &mut mine);
            }
            // The user marks a disputed record as it is now, never through a merge.
            let mut base = stored.clone();
            if settles {
                base.final_at = None;
                mine.final_at = None;
                base.paykit = base.paykit.filter(names_attempt);
            }
            if settles || rebuilds || marked && merges && base.paykit.is_none() {
                mine.paykit = mine.paykit.filter(names_attempt);
            }
            // Every write runs the Section 6 rules: set-once members, flags that
            // stay set, the timeout pair. Built on the current version, the host's
            // own change stands where the rules leave it the choice.
            let rules = match merged(read.as_ref(), &base, &mine) {
                Ok(merged) => merged,
                Err(SetOnceConflict(member)) => {
                    return Ok(SwapWrite::Conflict {
                        member: member.into(),
                    })
                }
            };
            mine = if merges {
                rules
            } else {
                own_change(rules, &mine, &base)
            };
            if compacted {
                // Final as it is: it only gains what was seen since.
                mine = SwapRecord {
                    observed: mine.observed,
                    preimage: mine.preimage,
                    ..stored.clone()
                };
            }
            mark_disputed(&mut mine, marked, Some(stored));
            // Rebuilt as disputed, nothing it holds is taken as evidence before its recovery;
            // rebuilt with its contract, it is that recovery.
            let awaited = awaits_recovery(stored, &mine, over_upload);
            if let Some(member) = awaited.filter(|_| !(rebuilds_disputed || rebuilds_contract)) {
                return Ok(SwapWrite::AwaitsRecovery { member });
            }
        } else {
            // Lost since the host read it, a record isn't compacted before it is rebuilt.
            if mine.compacted.is_some() && !rebuilds_compacted {
                return Err(WalletError::invalid("compacted"));
            }
            // Rebuilt from another store after a provider loss: nothing missing from it is
            // evidence (Section 9.2). With no contract it is disputed, unless its refusal shows
            // its end: `swap_commit` alone writes the record of a new swap.
            rebuilds_disputed |= disputed(&mine)
                || !rebuilds_compacted
                    && !mine.holds_contract()
                    && !crate::swap_payment::refused(&mine);
            let marked = rebuilds_disputed;
            mine.uploaded = if rebuilds_compacted {
                was_uploaded
            } else {
                marked || mine.recovered == Some(true)
            };
            if mine.uploaded && !rebuilds_compacted {
                mine.final_at = None;
                mine.paykit = mine.paykit.filter(names_attempt);
            }
            mark_disputed(&mut mine, marked, None);
        }
        let whole = replaces || rebuilds_compacted;
        if !whole && !recovery_fits(stored.as_ref(), &mine, over_upload) {
            return Err(WalletError::invalid("recovered"));
        }
        read = stored.clone();
        let value = serde_json::to_vec(&mine).map_err(|_| WalletError::invalid("record"))?;
        let fence = if whole {
            None
        } else {
            fence_of(stored.as_ref(), &mine, funds, rebuilds)?
        };
        let conditions = fence
            .map(|end| vec![server_time_in(None, Some(end))])
            .unwrap_or_default();
        match app.app_mut().put_record(&target, &value, conditions).await {
            Ok(_) => {
                return Ok(SwapWrite::Written {
                    json: String::from_utf8(value).map_err(|_| WalletError::invalid("record"))?,
                })
            }
            // The fence's condition failed: the service's time is past its end
            // (Dispatch wire 6.3).
            Err(error) if fence.is_some() && fence_closed(&error) => {
                return Ok(SwapWrite::FenceClosed)
            }
            Err(error) if is_conflict(&error) => last = Some(error),
            Err(error) => return Err(error.into()),
        }
    }
    // The record kept changing: the last conflict, for the host to retry.
    Err(last.map_or_else(|| later("the record kept changing"), Into::into))
}

/// The member that marks a record whose copies disagreed. `swap-protocol` keeps it among the
/// members it doesn't know.
const DISPUTED: &str = "disputed";

/// Whether `record` is marked as one whose copies disagreed (Section 6, `disputed`): its
/// `refusal`, `unfunded`, `timed_out` and `failed_back` prove no end. A compacted one never is.
pub(crate) fn disputed(record: &SwapRecord) -> bool {
    record.compacted.is_none() && record.extra.get(DISPUTED) == Some(&Value::Bool(true))
}

/// Mark `mine` disputed, or give it what `stored` says, whatever the host set.
fn mark_disputed(mine: &mut SwapRecord, marked: bool, stored: Option<&SwapRecord>) {
    let kept = stored.and_then(|stored| stored.extra.get(DISPUTED));
    let value = if marked {
        Some(Value::Bool(true))
    } else {
        // A compacted copy isn't disputed.
        kept.filter(|value| **value != Value::Bool(true)).cloned()
    };
    match value {
        Some(value) => mine.extra.insert(DISPUTED.into(), value),
        None => mine.extra.remove(DISPUTED),
    };
}

fn names_attempt(link: &PaykitLink) -> bool {
    link.attempt_id.is_some()
}

/// Take from `stored` how `mine`, rebuilt from another store, keeps what both hold: the time the
/// quote was checked, and each kept message of the same bytes. The stores differ there by design:
/// a listed quote is judged at its own `created_at`, and a contract met in a `swap.status` or
/// `swap.list` has no acceptance time (Section 6, "Kept messages").
fn keep_as_stored(stored: &SwapRecord, mine: &mut SwapRecord) {
    fn keep(stored: Option<&KeptMessage>, mine: Option<&mut KeptMessage>) {
        if let (Some(stored), Some(mine)) = (stored, mine) {
            if stored.msg == mine.msg {
                *mine = stored.clone();
            }
        }
    }
    if stored.quote_checked_at.is_some() && mine.quote == stored.quote {
        mine.quote_checked_at = stored.quote_checked_at.clone();
    }
    keep(stored.commit.as_ref(), mine.commit.as_mut());
    keep(stored.contract.as_ref(), mine.contract.as_mut());
}

/// Let the compacted copy `mine` replace the disputed, uploaded or rebuilt `stored` whole, with
/// each txid and preimage only `stored` holds (Section 6, `disputed`). The member that shows them
/// to be of different swaps, or of different ends, is returned.
fn replace_whole(
    stored: &SwapRecord,
    mine: &mut SwapRecord,
    was_uploaded: bool,
) -> Option<&'static str> {
    let named = stored.paykit.clone().filter(names_attempt);
    if named.is_some() && named != mine.paykit {
        return Some("paykit");
    }
    // Merged the other way round, with what says nothing of the swap here left out: ends the
    // mark takes back, and how the record was rebuilt.
    let other = SwapRecord {
        paykit: named,
        refusal: None,
        user_resolved: false,
        recovered: mine.recovered,
        quote_checked_at: mine.quote_checked_at.clone(),
        ..stored.clone()
    };
    let both = match merged(None, mine, &other) {
        Ok(both) => both,
        Err(SetOnceConflict(member)) => return Some(member),
    };
    mine.observed = both.observed;
    mine.preimage = both.preimage;
    // As the copy was, never marked by this write.
    mine.uploaded = was_uploaded;
    mark_disputed(mine, false, None);
    None
}

/// Whether `mine` may replace `stored` as far as `recovered` goes (Section 6): it comes with the
/// contract and stays, and is `true` exactly where the contract's absence proved nothing. On a
/// live record `true` would lift the fences and make a late contract count; on a record that was
/// lost, `false` would let a rebuilt contract be funded.
fn recovery_fits(stored: Option<&SwapRecord>, mine: &SwapRecord, over_upload: bool) -> bool {
    let kept = |stored: &SwapRecord| {
        stored.recovered == mine.recovered && stored.holds_contract() == mine.holds_contract()
    };
    let recoverable = |stored: &SwapRecord| over_upload || stored.uploaded || stored.user_resolved;
    stored.is_some_and(kept)
        || !stored.is_some_and(SwapRecord::holds_contract)
            && mine.recovered
                == mine
                    .holds_contract()
                    .then(|| stored.is_none_or(recoverable))
}

/// The fence of a write of `mine` over `stored` (Section 6): the first contract's ends at the
/// quote's `valid_until`, the first funding evidence's at the funding deadline. A recovered
/// contract and an uploaded record, whose missing members prove nothing, carry none: nobody
/// funds them. One that `rebuilds` keeps the evidence of another store (Section 9.2).
fn fence_of(
    stored: Option<&SwapRecord>,
    mine: &SwapRecord,
    funds: bool,
    rebuilds: bool,
) -> Result<Option<u64>, WalletError> {
    let funding = funding_evidence(mine) && !stored.is_some_and(funding_evidence);
    // Judged on what this write replaces: the record may have changed since the caller read it,
    // and evidence is never taken back.
    if funding && funds && ![Some(mine), stored].into_iter().flatten().all(fundable) {
        return Err(own_failure(SWAP_NOT_FUNDABLE));
    }
    if funding && !mine.holds_contract() {
        return Err(WalletError::invalid("contract"));
    }
    // A compacted record is past every deadline: its owner saw a late lockup.
    if mine.compacted.is_some() {
        return Ok(None);
    }
    // A recovery may bring a lockup seen on chain, but nobody funds a recovered contract.
    let recovery = mine.uploaded || mine.recovered == Some(true);
    let pays = mine.paykit.as_ref().is_some_and(|p| p.attempt_id.is_some());
    let refused = if recovery {
        mine.dir == Dir::Reverse && !rebuilds
    } else {
        pays && !funds
    };
    if funding && refused {
        return Err(WalletError::invalid("funding evidence"));
    }
    if recovery {
        return Ok(None);
    }
    let mut fence = None;
    if mine.contract.is_some() && !stored.is_some_and(SwapRecord::holds_contract) {
        let quote = mine.quote.as_deref().and_then(quote_of);
        let quote = quote.ok_or_else(|| WalletError::invalid("record"))?;
        fence = Some(quote.body.valid_until.saturating_mul(1000));
    }
    if funding {
        let deadline = funding_deadline_ms(mine).ok_or_else(|| WalletError::invalid("contract"))?;
        fence = Some(fence.map_or(deadline, |end: u64| end.min(deadline)));
    }
    Ok(fence)
}

/// Whether the record shows its owner may have funded the swap (Section 6, `funding_started`).
pub(crate) fn funding_evidence(record: &SwapRecord) -> bool {
    match record.dir {
        Dir::Reverse => record.funding_started,
        Dir::Submarine => record.observed.funding_txid.is_some(),
    }
}

/// When the time to fund the recorded contract ends, in service time (Section 5): counted from
/// its acceptance, or its `created_at` when it came inside a status. `None` when the record
/// doesn't tell.
pub(crate) fn funding_deadline_ms(record: &SwapRecord) -> Option<u64> {
    let kept = record.contract.as_ref()?;
    let start = match kept.accepted_at.as_deref() {
        Some(at) => parse_rfc3339(at).ok()?,
        None => {
            Message::parse(&unb64(&kept.msg).ok()?, &[])
                .ok()?
                .created_at_ms
        }
    };
    let quote = quote_of(record.quote.as_deref()?)?;
    Some(start.saturating_add(quote.body.fund_within_secs.saturating_mul(1000)))
}

impl NativeWallet {
    /// Sign a request of `kind` with `body` to `provider`, and queue it held by `held`, until
    /// a flush writes its reply grant.
    async fn swap_request(
        &self,
        provider: String,
        kind: &'static str,
        body: Map<String, Value>,
        held: fn(&[u8; 32]) -> Held,
        user_chose: bool,
    ) -> Result<SwapSent, WalletError> {
        self.with_wallet(move |app| {
            Box::pin(async move {
                app.app_mut().pending_duty_events().await?;
                runs_swap(app)?;
                app.read_first_after_restore().await?;
                let provider = other_identity(app, &provider)?;
                refuse_blocked(app, &provider).await?;
                let parsed = Kind::parse(kind).ok_or_else(|| WalletError::invalid(kind))?;
                // Checked before signing, so a bad input is the caller's; again with its size.
                kinds::check_body(parsed, &body, 0).map_err(|_| WalletError::invalid("body"))?;
                let signed =
                    app.app()
                        .sign_message(OutgoingMessage::new(provider, kind, body.clone()))?;
                // A request the provider would drop is never queued (Section 5).
                kinds::check_body(parsed, &body, signed.plaintext().json().len())
                    .map_err(|_| WalletError::invalid("body"))?;
                let hash = signed.hash();
                let hold = client::hold(&hash, &held(&provider))
                    .map_err(|_| WalletError::invalid(kind))?;
                // Kept beside the hold, so a refusal to it can be recorded with the request it
                // answers, also after a restart (Section 6, `refusal`).
                let kept = LocalWrite::Put {
                    key: sent_key(&hash),
                    value: serde_json::to_vec(&own_kept(app, signed.plaintext())?)
                        .map_err(|_| WalletError::invalid(kind))?,
                };
                let waiting = crate::swap_requests::wait(app, &hash).await?;
                let mut writes = vec![hold, kept, waiting];
                if let Some(quote_id) = body.get("quote_id").and_then(Value::as_str) {
                    writes.extend(
                        crate::swap_requests::after_final(app, &provider, quote_id, &hash).await?,
                    );
                }
                if user_chose {
                    writes.push(LocalWrite::Put {
                        key: crate::swap_requests::asked_key(&hash),
                        value: Vec::new(),
                    });
                }
                // Held until a flush has written the reply grant, which goes with every
                // request (Section 4.4): the outbox would skip a grant its copy of the lists
                // shows, and another own app may have pruned it.
                let msg_id = signed.msg_id().to_owned();
                let queued = match app
                    .app_mut()
                    .queue_signed_with(PROTOCOL, signed, &writes)
                    .await
                {
                    Ok(_) => app.app_mut().hold_message(PROTOCOL, &msg_id).await,
                    Err(error) => Err(error),
                };
                if queued.is_err() {
                    crate::swap_requests::recover_queued(app).await;
                }
                queued?;
                Ok(SwapSent {
                    hash: hex(&hash),
                    msg_id,
                })
            })
        })
        .await
    }

    /// Commit `writes` to swap's local state; with `held`, only while that hash is held, so a
    /// take leaves no slot for a hash nothing holds.
    async fn swap_local(&self, hash: [u8; 32], writes: Vec<LocalWrite>) -> Result<(), WalletError> {
        self.read_as(Command::Run, move |app| {
            Box::pin(async move {
                app.app_mut().pending_duty_events().await?;
                runs_swap(app)?;
                let held = client::held_key(&hash);
                if app.app().protocol_get(PROTOCOL, &held).await?.is_none() {
                    return Err(WalletError::invalid("hash"));
                }
                app.app_mut().protocol_commit(PROTOCOL, &writes).await?;
                Ok(())
            })
        })
        .await
    }
}

/// The prefix of [`sent_key`].
pub(crate) const SENT_PREFIX: &[u8] = b"sent/";

/// The local key of a request as kept before it was sent: `sent/<hash>`, the hash in
/// lowercase hex as under [`client::HELD_PREFIX`].
pub(crate) fn sent_key(hash: &[u8; 32]) -> Vec<u8> {
    [SENT_PREFIX, hex(hash).as_bytes()].concat()
}

/// The member a write of `mine` over `stored` changes that only recovery may write first, when
/// `stored` is an upload after a provider loss with no contract (`specs/swap/spec.md`
/// Section 6, "Several devices"): before a recovered contract, the record takes only
/// `user_resolved: true`, and once that is set, `final_at` too; a contract only as
/// `recovered: true`, with what it brings (`swap_id`, `lockup`) and the end of a `final_at`
/// from before the loss; never a refusal. A write that marks it disputed goes through with what
/// the mark takes back, and so does the user's mark that a disputed or rebuilt swap pays no
/// Paykit request. A disputed record's refusal proves no end, so it waits for its recovery too.
/// Such a record holding `user_resolved: true` still counts as an upload, and is never
/// compacted.
fn awaits_recovery(stored: &SwapRecord, mine: &SwapRecord, over_upload: bool) -> Option<String> {
    if stored.holds_contract()
        || stored.holds_refusal() && !disputed(mine)
        || stored.compacted.is_some()
        || !(over_upload || stored.uploaded || stored.user_resolved)
    {
        return None;
    }
    let (Ok(Value::Object(old)), Ok(Value::Object(new))) =
        (serde_json::to_value(stored), serde_json::to_value(mine))
    else {
        return Some("record".into());
    };
    let recovered = mine.contract.is_some() && mine.recovered == Some(true);
    let mut members: Vec<&String> = old.keys().chain(new.keys()).collect();
    members.sort();
    members.dedup();
    for member in members {
        if old.get(member) == new.get(member) {
            continue;
        }
        let allowed = match member.as_str() {
            // The upload is marked only by recovery's own write: one the merge emptied of
            // the rest would turn the record live with no contract.
            "uploaded" => recovered || mine.user_resolved || disputed(mine),
            // Kept by the bindings, never the host's.
            DISPUTED | "user_resolved" => true,
            "contract" | "recovered" | "swap_id" | "lockup" => recovered,
            // A contract makes a refusal beside it count for nothing, and the merge drops it.
            "refusal" => recovered && mine.refusal.is_none(),
            "paykit" => {
                let marks = |link: &Option<PaykitLink>| !link.as_ref().is_some_and(names_attempt);
                disputed(mine) && marks(&stored.paykit) && marks(&mine.paykit)
            }
            // A recovered contract ends a `final_at` set before the loss, as the merge does.
            "final_at" => {
                mine.user_resolved || (recovered || disputed(mine)) && mine.final_at.is_none()
            }
            _ => false,
        };
        if !allowed {
            return Some(member.clone());
        }
    }
    None
}

/// Refuse a wallet that doesn't run `swap`.
pub(crate) fn runs_swap(app: &Paykit) -> Result<(), WalletError> {
    if !app.app().protocols().contains(PROTOCOL) {
        return Err(WalletError::invalid("swap"));
    }
    // An app swaps only under a certificate holding `swap` (Section 2).
    if !app.app().cert().holds_scope("swap") {
        return Err(refused(paykit_sdk::Refusal::ScopeMissing("swap".into())));
    }
    Ok(())
}

/// The provider a swap message goes to: another identity (Section 2: no messages between
/// own apps).
pub(crate) fn other_identity(app: &Paykit, provider: &str) -> Result<[u8; 32], WalletError> {
    let provider = pubky_key(provider).map_err(|_| WalletError::invalid("provider"))?;
    if provider == app.app().identity() {
        return Err(WalletError::invalid("provider"));
    }
    Ok(provider)
}

/// Refuse a send to a provider the wallet's copy of the deny list names: it is given no reply
/// grant (Section 4.4), so nothing it answers would arrive.
pub(crate) async fn refuse_blocked(app: &Paykit, provider: &[u8; 32]) -> Result<(), WalletError> {
    if app.counterparty_blocked(provider).await? {
        return Err(provider_blocked());
    }
    Ok(())
}

fn provider_blocked() -> WalletError {
    paykit_sdk::PaykitError::from(paykit_sdk::Refusal::HeldForUser(
        paykit_sdk::HeldForUserReason::CounterpartyBlocked("the provider is blocked"),
    ))
    .into()
}

/// The error of a read that didn't show the Dispatch's record, for `reason`.
pub(crate) fn unread(reason: KeptReason) -> WalletError {
    match reason {
        KeptReason::Unreachable(why) => {
            paykit_sdk::PaykitError::from(paykit_sdk::Refusal::DispatchUnavailable(why)).into()
        }
        KeptReason::DispatchRefused { code } => AppError::Dispatch(ClientError::Dispatch {
            status: code.status(),
            code,
            message: String::new(),
            current: Value::Null,
            known_version: None,
            retry_after: None,
            head_present: false,
        })
        .into(),
        _ => later("the Dispatch's current write isn't one the app holds"),
    }
}

/// The record at `target` as a fresh read of the Dispatch shows it (Dispatch wire 7.4.9):
/// `None` when the Dispatch holds none. A read that couldn't reach the Dispatch is retried
/// later, one it refused keeps its code, and one whose current write the app doesn't hold
/// waits.
pub(crate) async fn fresh(
    app: &mut Paykit,
    target: &RecordTarget,
) -> Result<Option<SharedRecord>, WalletError> {
    match app.app_mut().read_record_fresh(target).await? {
        RecordRead::Fresh(held) => Ok(Some(held)),
        // The Dispatch holds none, or not yet the record the app holds, as before its upload
        // after a provider loss: the app's own copy is what there is.
        RecordRead::Kept {
            reason: KeptReason::NotFound,
            record,
        } => Ok(record),
        // A write the app refused or hasn't taken: its own copy, flagged or not taken, which
        // the caller sees (Dispatch spec 8.2).
        RecordRead::Kept {
            reason: KeptReason::Refused,
            record: Some(held),
        } if held.flagged || held.not_taken => Ok(Some(held)),
        RecordRead::Kept { reason, .. } => Err(unread(reason)),
        _ => Err(own_failure(SWAP_RECORD_UNREADABLE)),
    }
}

/// Whether a fresh read shows a record at `target`, as it does once a commit to its quote was
/// made.
pub(crate) async fn has_record(
    app: &mut Paykit,
    target: &RecordTarget,
) -> Result<bool, WalletError> {
    let held = fresh(app, target).await?;
    Ok(held.is_some_and(|held| !deleted(&held)))
}

/// [`fresh`], with the service time to judge the record at. A read can ask the service more
/// after the record's own answer, so the highest time by its end can be past a deadline that
/// was still open when the record was served. When one of its deadlines lies between, the
/// record is read again: what it lacks then, it lacked at the time returned.
pub(crate) async fn fresh_at(
    app: &mut Paykit,
    target: &RecordTarget,
) -> Result<(Option<SharedRecord>, Option<u64>), WalletError> {
    let before = app.app().highest_service_time();
    let mut held = fresh(app, target).await?;
    let after = app.app().highest_service_time();
    if closed_while_read(held.as_ref(), before, after) {
        held = fresh(app, target).await?;
    }
    Ok((held, after))
}

/// Whether a deadline of the record `held` shows may have passed between its own answer and the
/// end of its read, so that it is read again, as [`fresh_at`] does.
pub(crate) fn closed_while_read(
    held: Option<&SharedRecord>,
    before: Option<u64>,
    after: Option<u64>,
) -> bool {
    let record = held.and_then(|held| match &held.content {
        RecordContent::Value(json) => known_record(json),
        _ => None,
    });
    record.is_some_and(|record| deadline_between(&record, before, after))
}

/// Whether the quote's end or the funding deadline of `record` lies between two service times.
pub(crate) fn deadline_between(
    record: &SwapRecord,
    before: Option<u64>,
    after: Option<u64>,
) -> bool {
    let quote_end = record.quote.as_deref().and_then(quote_of);
    let quote_end = quote_end.map(|quote| quote.body.valid_until.saturating_mul(1000));
    [quote_end, funding_deadline_ms(record)]
        .into_iter()
        .flatten()
        .any(|end| before.is_none_or(|at| at <= end) && after.is_some_and(|at| at >= end))
}

/// A held or answer slot that doesn't parse: the store is corrupt.
pub(crate) fn corrupt() -> WalletError {
    AppError::Store(pubky_dispatch_client::store::StoreError::Corrupt).into()
}

/// One of Paykit's refusals, as a payment gives it.
fn refused(refusal: paykit_sdk::Refusal) -> WalletError {
    paykit_sdk::PaykitError::from(refusal).into()
}

/// The answer to a new swap while the wallet reconciles: held for the user, who ends the
/// reconcile, as a payment then is.
pub(crate) fn reconciling() -> WalletError {
    refused(paykit_sdk::Refusal::HeldForUser(
        paykit_sdk::HeldForUserReason::DispatchClient(
            "a wallet that reconciles commits to no new swap".into(),
        ),
    ))
}

/// A wait: the same call made again later can succeed, with nothing for the user to do.
pub(crate) fn later(reason: &'static str) -> WalletError {
    refused_now(paykit_sdk::NotNowReason::CallAgain(reason))
}

/// Send what earlier calls wrote and the Dispatch hasn't answered, and say whether some of it is
/// left. What a read shows isn't what this app wrote last then, so a call that goes by the read
/// waits ([`EARLIER_WRITE_WAITS`]): that write may still land after it.
pub(crate) async fn writes_wait(app: &mut Paykit) -> Result<bool, WalletError> {
    Ok(app.app_mut().send_kept_batches().await? != KeptBatchesLeft::Nothing)
}

pub(crate) const EARLIER_WRITE_WAITS: &str = "an earlier write waits to be sent";

/// A wait for `reason`.
pub(crate) fn refused_now(reason: paykit_sdk::NotNowReason) -> WalletError {
    paykit_sdk::PaykitError::from(paykit_sdk::Refusal::NotNow(reason)).into()
}

/// A `409 conflict` for a failed `server_time_in` condition, whose `current` names the
/// service's time (Dispatch wire 6.3, 7.6).
fn fence_closed(error: &AppError) -> bool {
    matches!(
        error,
        AppError::Dispatch(ClientError::Dispatch { code: ErrorCode::Conflict, current, .. })
            if current.get("server_time").is_some()
    )
}

pub(crate) fn is_conflict(error: &AppError) -> bool {
    error.code() == Some(ErrorCode::Conflict)
}

fn parse_record(json: &str) -> Result<SwapRecord, WalletError> {
    known_record(json.as_bytes()).ok_or_else(|| WalletError::invalid("record"))
}

/// The record's target for the swap of `quote_id` with `provider`.
pub(crate) fn target(provider: &[u8; 32], quote_id: &str) -> Result<RecordTarget, WalletError> {
    let quote = kinds::uuid_bytes(quote_id).ok_or_else(|| WalletError::invalid("quote_id"))?;
    Ok(RecordTarget::new(
        collection::collection(),
        &collection::natural_key(provider, &quote),
    ))
}

/// The quote message a record's `quote` frame carries, whatever its bounds. Whether the wallet
/// would still take it ([`takes_quote`]) doesn't count: the attempt of a recorded swap has to end
/// whatever its quote.
pub(crate) fn quote_of(frame: &str) -> Option<Chained<Quote>> {
    signed_quote(frame).map(|(quote, _)| quote)
}

/// The quote message a `quote` frame carries, and when its provider signed it. No bound is
/// judged: [`takes_quote`] does that for one the wallet acts on.
pub(crate) fn signed_quote(frame: &str) -> Option<(Chained<Quote>, u64)> {
    let bytes = unb64(frame).ok()?;
    // A frame is strict JSON of at most 12,288 bytes (Section 4.2 step 0 and 1).
    if bytes.len() > MAX_FRAME {
        return None;
    }
    let doc: FrameDoc = pubky_dispatch_core::json::parse_json(&bytes).ok()?;
    // The record keeps the frame without its bearer invite code (Section 6, "Kept messages").
    if doc.v != 1 || doc.kind != "swap.frame" || doc.invite.is_some() {
        return None;
    }
    let message = unb64(&doc.message).ok()?;
    let created_at = Message::parse(&message, &[]).ok()?.created_at_ms;
    Some((Chained::<Quote>::parse(&message).ok()?, created_at))
}

/// Whether the wallet takes `quote` at `now_ms`, wherever it comes from. It keeps the bounds of
/// Section 5 that it alone shows. Its provider signed it, at `created_at`, within the clock
/// tolerance, and it hasn't ended and lasts no longer from then than a quote may (Section 7.1
/// step 1).
pub(crate) fn takes_quote(quote: &Quote, created_at: u64, now_ms: u64) -> bool {
    let bounded = quote.check_bounds().is_ok() && leaves_time(quote) && funding_time_bounded(quote);
    bounded
        && created_at.abs_diff(now_ms) <= CLOCK_TOLERANCE_MS
        && quote.valid_until > now_ms / 1000
        && quote.valid_until <= (created_at / 1000).saturating_add(QUOTE_LIFETIME_S)
}

/// The quote's bounds that need the lockup's expected confirmation, counted from the contract's
/// height (Section 5, Timeout and confirmation bounds).
fn leaves_time(quote: &Quote) -> bool {
    let after_lockup = match quote.dir {
        Dir::Reverse => REVERSE_CLAIM_BLOCKS,
        Dir::Submarine => SUBMARINE_BLOCKS,
    };
    quote
        .required_confirmations
        .checked_add(after_lockup)
        .is_some_and(|needed| needed <= quote.htlc_timeout_blocks)
}

/// Whether the quote's `fund_within_secs` is within its bounds: nothing is funded within no
/// time, nor once the contract has timed out (Section 5, Bounds of `fund_within_secs`).
fn funding_time_bounded(quote: &Quote) -> bool {
    (1..=quote.htlc_timeout_blocks.saturating_mul(BLOCK_S)).contains(&quote.fund_within_secs)
}

/// The app's own message, kept as the swap's record keeps it before it is sent.
fn own_kept(
    app: &Paykit,
    plaintext: &pubky_dispatch_core::message::MessagePlaintext,
) -> Result<KeptMessage, WalletError> {
    let swap = app.app();
    let cert = serde_json::to_value(swap.cert().signed())
        .map_err(|_| WalletError::invalid("certificate"))?;
    Ok(KeptMessage {
        app_id: Sender {
            identity: swap.identity(),
            app_id: swap.app_id(),
        }
        .app_id_text(),
        sig: b64(&plaintext.signature()),
        msg: b64(plaintext.json()),
        cert,
        accepted_at: None,
    })
}

/// The merged record `rules`, with what the host may choose itself in a write built on the
/// current version `stored`: a `final_at` where `stored` has none and the merge kept the
/// change it rests on, the transactions it saw (one replacing another, which only the host
/// knows), and its own values of members this version doesn't know.
fn own_change(mut rules: SwapRecord, mine: &SwapRecord, stored: &SwapRecord) -> SwapRecord {
    let kept_pair = !(mine.unfunded && !rules.unfunded || mine.timed_out && !rules.timed_out);
    if stored.final_at.is_none() && rules.compacted.is_none() && kept_pair {
        rules.final_at = mine.final_at.clone();
    }
    rules.observed = Observed {
        funding_txid: mine
            .observed
            .funding_txid
            .clone()
            .or(rules.observed.funding_txid),
        claim_txid: mine
            .observed
            .claim_txid
            .clone()
            .or(rules.observed.claim_txid),
    };
    for (key, value) in &mine.extra {
        rules.extra.insert(key.clone(), value.clone());
    }
    rules
}

/// `mine` merged into `stored`, built on `read` when it was. A status `mine` only carries over
/// from `read` is no new one, so it never replaces one `stored` took at the same time.
fn merged(
    read: Option<&SwapRecord>,
    stored: &SwapRecord,
    mine: &SwapRecord,
) -> Result<SwapRecord, SetOnceConflict> {
    let brings_status = read.is_none_or(|read| {
        (&mine.state, &mine.detail, &mine.state_at) != (&read.state, &read.detail, &read.state_at)
    });
    merge_change(stored, mine, brings_status)
}

/// The record `json` holds, `None` for one of a version whose rules this app doesn't know.
pub(crate) fn known_record(json: &[u8]) -> Option<SwapRecord> {
    let mut record: SwapRecord = serde_json::from_slice(json).ok()?;
    // A disputed record counts as an upload in every rule (Section 6, `disputed`), also where
    // its writer left that out.
    record.uploaded |= disputed(&record);
    (record.v == 1).then_some(record)
}

/// The swap's record as the Dispatch holds it, `None` once deleted. A record this app can't
/// open or parse is never written over: one that doesn't open yet is a wait, and one that
/// doesn't parse is the user's to see, since no wait changes it.
fn stored_record(record: &SharedRecord) -> Result<Option<SwapRecord>, WalletError> {
    match &record.content {
        RecordContent::Value(json) => known_record(json)
            .map(Some)
            .ok_or_else(|| own_failure(SWAP_RECORD_UNREADABLE)),
        RecordContent::Deleted => Ok(None),
        RecordContent::Unreadable(_) => Err(later("the record doesn't open yet")),
    }
}

/// Whether the record's current write is an upload after a provider loss, or a copy from
/// before the loss that the new Dispatch doesn't hold yet (its read leaves no condition
/// naming it, so the lost generation tells it).
pub(crate) async fn upload_current(
    app: &Paykit,
    record: &SharedRecord,
) -> Result<bool, WalletError> {
    if matches!(
        app.app().record_condition(&record.key).await?,
        Condition::RecordCurrent { .. }
    ) {
        return Ok(true);
    }
    Ok(app
        .app()
        .own_identity()
        .body()
        .recovery_from
        .is_some_and(|lost| record.version.generation <= lost))
}

/// [`record_read`], with whether its current write is an upload or a pre-loss copy.
async fn record_read_of(
    app: &Paykit,
    record: &SharedRecord,
) -> Result<Option<SwapRecordRead>, WalletError> {
    let upload = upload_current(app, record).await?;
    Ok(record_read(record).map(|mut read| {
        read.upload_current = upload;
        read
    }))
}

fn record_read(record: &SharedRecord) -> Option<SwapRecordRead> {
    let RecordContent::Value(json) = &record.content else {
        return None;
    };
    let parsed = known_record(json)?;
    Some(SwapRecordRead {
        provider: parsed.provider,
        quote_id: parsed.quote_id,
        json: String::from_utf8(json.clone()).ok()?,
        doubtful: record.doubtful,
        not_taken: record.not_taken,
        flagged: record.flagged,
        // Another write at its version is a conflicting copy too (Dispatch spec 12.6).
        divergent: record.divergent || record.different_write_at_held_version,
        upload_current: false,
        service_time_ms: None,
    })
}

fn role_of(name: &[u8]) -> Option<SwapRole> {
    Some(match name {
        b"contract" => SwapRole::Contract,
        b"status" => SwapRole::Status,
        b"preimage" => SwapRole::Preimage,
        b"refusal" => SwapRole::Refusal,
        b"answer" => SwapRole::Answer,
        _ => return None,
    })
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn unhex(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64 || !text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(text.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(out)
}
