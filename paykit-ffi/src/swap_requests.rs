//! The reply grants of the swap's queued requests (`specs/swap/spec.md` Sections 4.4 and 9.3).
//!
//! A `swap.status_request` or `swap.list_request` is queued held, so it can be asked offline.
//! Each flush writes the provider's reply grant again and only then lets the request go. The
//! outbox writes no grant of its own for it, since it would skip one its copy of the lists
//! shows, and wouldn't look at the deny list.

use crate::swap::{
    closed_while_read, disputed, quote_of, sent_key, target, unhex, upload_current, SENT_PREFIX,
};
use crate::WalletError;
use paykit_sdk::{Paykit, PaykitError};
use pubky_dispatch_client::app::{
    AppError, Delivery, KeptBatchStatus, KeptReason, LocalWrite, OpBatch, QueuedMessage,
    RecordContent, RecordRead, RecordTarget, Refusal, ReplyGrantOnRelease, SharedRecord,
};
use pubky_dispatch_core::admission::PeerReason;
use pubky_dispatch_core::claims::{AttemptView, ClaimStatus, ClaimView, Outcome};
use pubky_dispatch_core::enc::{b64, pubky_key, unb64};
use pubky_dispatch_core::message::Message;
use pubky_dispatch_core::ops::OpKind;
use swap_protocol::client::{self, Held, Role};
use swap_protocol::collection;
use swap_protocol::kinds::{uuid_bytes, Dir};
use swap_protocol::record::{KeptMessage, SwapRecord};
use swap_protocol::PROTOCOL;

use std::collections::BTreeSet;

/// The local keys of the listing requests the user chose to make, `asked/<hash>`: that choice
/// is what a reconciling app may grant on when no record shows the swap (Section 9.3).
const ASKED_PREFIX: &[u8] = b"asked/";

/// The local keys of the waiting requests a restore brought back, `carried/<hash>`: the client
/// adds no restore hold to a message already held, so the wallet marks them itself.
const CARRIED_PREFIX: &[u8] = b"carried/";

/// The local keys of the requests each flush checks and grants for, `waiting/<hash>`:
/// [`WAITS`], [`WAITS_ON_EVIDENCE`] or [`RESTORED`], then the ID of the batch the client keeps
/// with that grant, if it keeps one. The mark outlives the release, so a request the flush
/// couldn't deliver is held again after it and checked at the next one ([`finish_queued`]).
const WAITING_PREFIX: &[u8] = b"waiting/";

/// The local keys of the status requests made after the wallet saw their swap final,
/// `after_final/<hash>`, which Section 6 keeps open past that end: the `final_at` it saw.
const AFTER_FINAL_PREFIX: &[u8] = b"after_final/";

/// The local key held from a restore until the wallet reconciles no more: only a restored app
/// needs Section 9.3's evidence for the requests it makes, not one that reconciles after a
/// feed gap or a provider loss (Section 4.4).
const RESTORING_KEY: &[u8] = b"restoring";

/// A request that gets its grant whatever the records show (Section 4.4).
const WAITS: u8 = 0;
/// One made while the wallet reconciled after a restore, so granted only on Section 9.3's
/// evidence, also once reconcile mode is over.
const WAITS_ON_EVIDENCE: u8 = 1;
/// One a restore brought back and [`settle_requests`] kept open: granted on that evidence too,
/// and sent with no grant for a provider the user blocked, as Section 9.3 releases it.
const RESTORED: u8 = 2;

/// The local write that has the request `hash` made now wait for its reply grant.
pub(crate) async fn wait(app: &Paykit, hash: &[u8; 32]) -> Result<LocalWrite, AppError> {
    let mark = if restoring(app).await? {
        WAITS_ON_EVIDENCE
    } else {
        WAITS
    };
    Ok(LocalWrite::Put {
        key: waiting_key(hash),
        value: vec![mark],
    })
}

/// Whether the wallet reconciles after a restore.
async fn restoring(app: &Paykit) -> Result<bool, AppError> {
    Ok(app.app().reconcile_mode()
        && app
            .app()
            .protocol_get(PROTOCOL, RESTORING_KEY)
            .await?
            .is_some())
}

/// Forget the restore once the wallet reconciles no more.
pub(crate) async fn end_restored(app: &mut Paykit) -> Result<(), AppError> {
    let swap = app.app_mut();
    if !swap.protocols().contains(PROTOCOL) {
        return Ok(());
    }
    if !swap.reconcile_mode() && swap.protocol_get(PROTOCOL, RESTORING_KEY).await?.is_some() {
        let ended = LocalWrite::Delete {
            key: RESTORING_KEY.to_vec(),
        };
        swap.protocol_commit(PROTOCOL, &[ended]).await?;
    }
    Ok(())
}

/// The local write that marks the status request `hash` made now as one made after the wallet
/// saw the swap of `quote_id` final, when the record it holds shows that.
pub(crate) async fn after_final(
    app: &Paykit,
    provider: &[u8; 32],
    quote_id: &str,
    hash: &[u8; 32],
) -> Result<Option<LocalWrite>, WalletError> {
    let key = app.app().record_key(&target(provider, quote_id)?)?;
    let Some(held) = app.app().shared_record(&key).await? else {
        return Ok(None);
    };
    let Some(record) = trusted_record(&held) else {
        return Ok(None);
    };
    let read = ReadNow {
        upload: held.divergent || upload_current(app, &held).await?,
        conflicting: held.divergent,
        record,
    };
    Ok(end_seen(&read).map(|end| LocalWrite::Put {
        key: after_final_key(hash),
        value: end.to_vec(),
    }))
}

/// Which end of the swap `read` shows: its `final_at`, which every merge keeps until the swap
/// reopens and then drops, so a second end closes the requests made after the first. A record
/// that isn't final shows none, also where an upload undid the end its `final_at` still dates.
fn end_seen(read: &ReadNow) -> Option<&[u8]> {
    let end = read.record.final_at.as_deref()?;
    read.is_final().then_some(end.as_bytes())
}

/// Whether the wallet made the status request `hash` after it saw the end `read` shows.
async fn made_after(app: &Paykit, read: &ReadNow, hash: &[u8; 32]) -> Result<bool, AppError> {
    let seen = app
        .app()
        .protocol_get(PROTOCOL, &after_final_key(hash))
        .await?;
    Ok(seen.is_some() && seen.as_deref() == end_seen(read))
}

fn after_final_key(hash: &[u8; 32]) -> Vec<u8> {
    [AFTER_FINAL_PREFIX, crate::swap::hex(hash).as_bytes()].concat()
}

/// The local key of the request `hash` waiting for its reply grant.
fn waiting_key(hash: &[u8; 32]) -> Vec<u8> {
    [WAITING_PREFIX, crate::swap::hex(hash).as_bytes()].concat()
}

fn carried_key(hash: &[u8; 32]) -> Vec<u8> {
    [CARRIED_PREFIX, crate::swap::hex(hash).as_bytes()].concat()
}

/// Whether `kind` is a request, which a flush grants for.
fn is_request(kind: &str) -> bool {
    matches!(kind, "swap.status_request" | "swap.list_request")
}

/// The local key of the user's choice to make the request `hash`.
pub(crate) fn asked_key(hash: &[u8; 32]) -> Vec<u8> {
    [ASKED_PREFIX, crate::swap::hex(hash).as_bytes()].concat()
}

/// Every local write that forgets the request `hash`.
pub(crate) fn forget(hash: &[u8; 32]) -> Vec<LocalWrite> {
    let mut writes = client::release(hash).to_vec();
    writes.push(LocalWrite::Delete {
        key: sent_key(hash),
    });
    for key in [
        asked_key(hash),
        carried_key(hash),
        waiting_key(hash),
        after_final_key(hash),
    ] {
        writes.push(LocalWrite::Delete { key });
    }
    writes
}

/// What a restore changes for the requests it brought back: each is marked for
/// [`settle_requests`], and the user's choices to ask for a listing end, to be made again. This
/// app may have broadcast after the backup, so it vouches for none of its claim attempts.
pub(crate) async fn restored_writes(app: &Paykit) -> Result<Vec<LocalWrite>, AppError> {
    let mut writes = vec![
        LocalWrite::DeletePrefix {
            prefix: ASKED_PREFIX.to_vec(),
        },
        LocalWrite::DeletePrefix {
            prefix: crate::swap_claim::OWN_PREFIX.to_vec(),
        },
        LocalWrite::Put {
            key: RESTORING_KEY.to_vec(),
            value: Vec::new(),
        },
    ];
    for queued in app.app().queued_messages(PROTOCOL).await? {
        let waits = app
            .app()
            .protocol_get(PROTOCOL, &waiting_key(&queued.hash))
            .await?
            .is_some();
        if is_request(&queued.kind) && (queued.held || waits) {
            writes.push(LocalWrite::Put {
                key: carried_key(&queued.hash),
                value: Vec::new(),
            });
        }
    }
    Ok(writes)
}

/// Whether the request `queued` is one a restore brought back and nothing settled yet.
pub(crate) async fn from_restore(app: &Paykit, queued: &QueuedMessage) -> Result<bool, AppError> {
    Ok(queued.restore_held
        || app
            .app()
            .protocol_get(PROTOCOL, &carried_key(&queued.hash))
            .await?
            .is_some())
}

/// Make the swap's queue ready before anything sends it: withdraw the commits a restore carried
/// ([`crate::reconcile::withdraw_swap_commits`]) and finish what a stop left out
/// ([`finish_queued`]). Run at the restore, at the load and before a flush. Returns `false`, with
/// nothing done, while the client is stopped by an alarm, is paused for another copy of the app,
/// left, or is no longer current: it sends nothing then, and the wallet must still open for the
/// host to recover it.
pub(crate) async fn ready_queue(app: &mut Paykit) -> Result<bool, PaykitError> {
    let ready = async {
        crate::reconcile::withdraw_swap_commits(app).await?;
        finish_queued(app).await?;
        end_restored(app).await?;
        Ok(())
    }
    .await;
    match ready {
        Ok(()) => Ok(true),
        Err(PaykitError::Client(AppError::Refused(
            Refusal::Stopped | Refusal::Paused | Refusal::Left | Refusal::Gone,
        ))) => Ok(false),
        Err(error) => Err(error),
    }
}

/// [`ready_queue`] on the store read again, before any call that works the outbox: after a store
/// failure a request may still be let go, or a commit still ask for a grant. A failure here
/// stops the call before it sends anything. Returns `false` also for a wallet without `swap`.
pub(crate) async fn ready_outbox(app: &mut Paykit) -> Result<bool, PaykitError> {
    if !app.app().protocols().contains(PROTOCOL) {
        return Ok(false);
    }
    app.app_mut().pending_duty_events().await?;
    ready_queue(app).await
}

/// Hold each request with a [`WAITING_PREFIX`] mark that isn't held: one a stop left so right
/// after it was queued, or one a flush let go and didn't deliver. Only a flush lets them go, so
/// nothing else that works the outbox sends one, or sends it again, before its checks and its
/// grant. One a flush under way let go isn't held: it goes now. And have the outbox add no
/// grant to a commit, whose own batch carries it.
async fn finish_queued(app: &mut Paykit) -> Result<(), AppError> {
    let going = app.messages_to_send();
    for queued in app.app().queued_messages(PROTOCOL).await? {
        if queued.kind == "swap.commit" {
            app.app_mut()
                .release_message(PROTOCOL, &queued.msg_id, ReplyGrantOnRelease::Withheld)
                .await?;
            continue;
        }
        if is_request(&queued.kind)
            && !queued.held
            && !going.contains(&queued.msg_id)
            && app
                .app()
                .protocol_get(PROTOCOL, &waiting_key(&queued.hash))
                .await?
                .is_some()
        {
            app.app_mut().hold_message(PROTOCOL, &queued.msg_id).await?;
        }
    }
    Ok(())
}

/// After a store failure that may have left a message queued without what [`finish_queued`]
/// adds: read the store again and add it. A failure here leaves it to [`ready_outbox`].
pub(crate) async fn recover_queued(app: &mut Paykit) {
    if app.app_mut().pending_duty_events().await.is_ok() {
        let _ = finish_queued(app).await;
    }
}

/// Forget the request `hash`: one still queued is withdrawn first, so none is sent that the
/// wallet no longer holds.
pub(crate) async fn withdraw(app: &mut Paykit, hash: &[u8; 32]) -> Result<(), AppError> {
    for queued in app.app().queued_messages(PROTOCOL).await? {
        if is_request(&queued.kind) && queued.hash == *hash {
            let withdrawn = app
                .app_mut()
                .withdraw_message(PROTOCOL, &queued.msg_id)
                .await;
            match withdrawn {
                // A removed app never sends it, so there is nothing to give up.
                Err(AppError::Refused(Refusal::Gone)) if app.app_removed() => {}
                told => {
                    told?;
                }
            }
        }
    }
    app.app_mut()
        .protocol_commit(PROTOCOL, &forget(hash))
        .await?;
    Ok(())
}

/// Write the provider's reply grant for the request `queued`, and return whether it is
/// written: one the client can't write yet waits. A batch the client keeps with it is
/// remembered and sent again by the client: another one would only queue behind it. Once that
/// one applied, the grant is written anew, since another own app may have pruned it since.
async fn grant(app: &mut Paykit, queued: &QueuedMessage) -> Result<bool, AppError> {
    let key = waiting_key(&queued.hash);
    let mark = app
        .app()
        .protocol_get(PROTOCOL, &key)
        .await?
        .unwrap_or_default();
    let (mark, kept) = mark
        .split_first()
        .map_or((WAITS_ON_EVIDENCE, &[][..]), |(mark, id)| (*mark, id));
    if let Ok(id) = <[u8; 16]>::try_from(kept) {
        if let Some(KeptBatchStatus::Kept { .. }) = app.app().kept_batch(id).await? {
            return Ok(false);
        }
    }
    let submitted = app
        .app_mut()
        .submit_batch(OpBatch::new().op(OpKind::AllowPut {
            pubky: queued.to,
            reason: PeerReason::Reply,
        }))
        .await;
    if let Err(error) = submitted {
        // Nothing was written: the client owes something first, such as its evidence after a
        // provider loss (Dispatch spec 12.6 step 3), or has no room to keep the batch.
        if matches!(error, AppError::Refused(Refusal::NotNow(_))) {
            return Ok(false);
        }
        if let Some(id) = error.kept_batch() {
            let value = [&[mark][..], &id].concat();
            app.app_mut()
                .protocol_commit(PROTOCOL, &[LocalWrite::Put { key, value }])
                .await?;
        }
        return Err(error);
    }
    Ok(true)
}

/// The requests of one flush to a provider. The grant of each request waiting for it is written,
/// and then the request goes (Section 4.4). One whose grant can't be written now waits for the
/// next flush and holds up no other, nor does one that fails for another reason, whose error is
/// told once the rest had their turn. Once one was tried and not delivered, the others of its
/// kind wait too, so a provider that can't be reached costs one try for each kind. The other
/// kind still goes: a provider may take status requests and no listing requests (Section 3).
/// What a restore brought back is [`settle_requests`]'s.
///
/// Each goes on its own, the least tried first, and is let go only once the one before was
/// tried: [`Pass::send_next`] is called again then.
pub(crate) struct Pass {
    provider: [u8; 32],
    /// The requests that had their turn.
    done: BTreeSet<String>,
    /// The one let go last, with the tries it had.
    out: Option<(QueuedMessage, u64)>,
    /// The kinds of which one was tried and not delivered.
    undelivered: BTreeSet<String>,
    /// A grant couldn't be written: no other is tried.
    ungranted: bool,
    failed: Option<WalletError>,
}

impl Pass {
    pub(crate) fn new(provider: [u8; 32]) -> Self {
        Self {
            provider,
            done: BTreeSet::new(),
            out: None,
            undelivered: BTreeSet::new(),
            ungranted: false,
            failed: None,
        }
    }

    /// Hold the last request again unless it left the queue, and let the next one go. Returns
    /// its message ID, `None` once each had its turn. A failure ends the pass and is told, not
    /// one before it. The deny list was read as the pass began ([`providers`]).
    pub(crate) async fn send_next(
        &mut self,
        app: &mut Paykit,
    ) -> Result<Option<String>, WalletError> {
        let sent = self.let_next_go(app).await;
        if sent.is_err() {
            // What failed may have left one let go, or the store to be read again.
            recover_queued(app).await;
        }
        sent
    }

    async fn let_next_go(&mut self, app: &mut Paykit) -> Result<Option<String>, WalletError> {
        if let Some((queued, tried)) = self.out.take() {
            // Only after a next flush's checks is it tried again. One that made no try, as when
            // the service's time can't be read for it, says nothing of the provider. A try that
            // found the provider still out of reach may not count.
            let swap = app.app_mut();
            if swap.hold_message(PROTOCOL, &queued.msg_id).await? {
                let left = swap.outbox_delivery(&queued.msg_id).await?;
                if left.is_some_and(|left| left.unreached || left.tries > tried) {
                    self.undelivered.insert(queued.kind);
                }
            }
        }
        while let Some((tried, queued)) = self.next(app).await? {
            self.done.insert(queued.msg_id.clone());
            let blocked = app.counterparty_blocked_as_read(&self.provider).await;
            let goes = match blocked {
                Ok(blocked) => may_go(app, &queued, blocked, &mut self.ungranted).await,
                Err(error) => Err(error.into()),
            };
            match goes {
                Ok(true) => {}
                Ok(false) => continue,
                Err(error) if error.refuses_app() => return Err(error),
                Err(error) => {
                    // The store may have to be read again before the next.
                    recover_queued(app).await;
                    if !waits_after(&error) {
                        self.failed.get_or_insert(error);
                    }
                    continue;
                }
            }
            let swap = app.app_mut();
            swap.release_message(PROTOCOL, &queued.msg_id, ReplyGrantOnRelease::Withheld)
                .await?;
            swap.flush_message_apart(&queued.msg_id).await?;
            let msg_id = queued.msg_id.clone();
            self.out = Some((queued, tried));
            return Ok(Some(msg_id));
        }
        Ok(None)
    }

    /// The least tried request that waits and may still go, with its tries.
    async fn next(&self, app: &Paykit) -> Result<Option<(u64, QueuedMessage)>, AppError> {
        let mut next: Option<(u64, QueuedMessage)> = None;
        for queued in waiting_requests(app).await? {
            if queued.to != self.provider
                || self.done.contains(&queued.msg_id)
                || self.undelivered.contains(&queued.kind)
            {
                continue;
            }
            let tried = tries(app, &queued.msg_id).await?;
            if next.as_ref().is_none_or(|(least, _)| tried < *least) {
                next = Some((tried, queued));
            }
        }
        Ok(next)
    }

    /// How the pass went, once each request had its turn: its first failure.
    pub(crate) fn end(self) -> Result<(), WalletError> {
        self.failed.map_or(Ok(()), Err)
    }
}

/// The providers a request may go to now, each of which a flush gives a [`Pass`].
pub(crate) async fn providers(app: &mut Paykit) -> Result<BTreeSet<[u8; 32]>, PaykitError> {
    let mut providers = BTreeSet::new();
    let mut lists_read = false;
    for queued in waiting_requests(app).await? {
        let blocked = blocked(app, &queued.to, &mut lists_read).await?;
        if !held_back(blocked, mark(app, &queued.hash).await?) {
            providers.insert(queued.to);
        }
    }
    Ok(providers)
}

/// The requests a flush lets go: all that wait, but for those a restore still holds.
async fn waiting_requests(app: &Paykit) -> Result<Vec<QueuedMessage>, AppError> {
    let mut waiting = Vec::new();
    for queued in app.app().queued_messages(PROTOCOL).await? {
        if is_request(&queued.kind) && queued.held && !from_restore(app, &queued).await? {
            waiting.push(queued);
        }
    }
    Ok(waiting)
}

/// Whether the user blocked `provider`, `None` while the wallet's copy of the deny list can't
/// tell. One read of the lists serves a pass over several requests, also one that failed:
/// `lists_read` says whether the pass made it.
async fn blocked(
    app: &mut Paykit,
    provider: &[u8; 32],
    lists_read: &mut bool,
) -> Result<Option<bool>, PaykitError> {
    if std::mem::replace(lists_read, true) {
        app.counterparty_blocked_as_read(provider).await
    } else {
        app.counterparty_blocked_now(provider).await
    }
}

/// Why the request `hash` waits: [`WAITS`], [`WAITS_ON_EVIDENCE`] or [`RESTORED`].
async fn mark(app: &Paykit, hash: &[u8; 32]) -> Result<Option<u8>, AppError> {
    let mark = app.app().protocol_get(PROTOCOL, &waiting_key(hash)).await?;
    Ok(mark.and_then(|mark| mark.first().copied()))
}

/// Whether a request with `mark` waits on, since the user `blocked` its provider or the copy of
/// the deny list can't tell. One a restore brought back goes to a blocked provider too, with no
/// grant.
fn held_back(blocked: Option<bool>, mark: Option<u8>) -> bool {
    match blocked {
        Some(false) => false,
        Some(true) => mark != Some(RESTORED),
        None => true,
    }
}

/// How many times the queued message `msg_id` was tried.
async fn tries(app: &Paykit, msg_id: &str) -> Result<u64, AppError> {
    Ok(match app.app().delivery(msg_id).await? {
        Some(Delivery::Queued { tries, .. }) => tries,
        _ => 0,
    })
}

/// Whether the waiting request `queued` may go now: its grant is written, or it goes with none.
/// The deny list can hold it back ([`held_back`]). While the wallet reconciles after a restore,
/// and for a request made then, the grant needs Section 9.3's evidence, and a request without it
/// goes with no grant. Every request has its own grant, since another own app may prune the last
/// one at any time. `ungranted` says that this pass couldn't write one: it tries no other.
async fn may_go(
    app: &mut Paykit,
    queued: &QueuedMessage,
    blocked: Option<bool>,
    ungranted: &mut bool,
) -> Result<bool, WalletError> {
    let mark = mark(app, &queued.hash).await?;
    if held_back(blocked, mark) {
        return Ok(false);
    }
    let grants = blocked == Some(false)
        && ((mark == Some(WAITS) && !restoring(app).await?)
            || app
                .app()
                .protocol_get(PROTOCOL, &asked_key(&queued.hash))
                .await?
                .is_some()
            || shows_need(app, queued).await?);
    if !grants {
        return Ok(true);
    }
    if *ungranted {
        return Ok(false);
    }
    let written = grant(app, queued).await;
    *ungranted = !matches!(written, Ok(true));
    Ok(written?)
}

/// Settle the requests a restore brought back (Section 9.3): withdraw each one Section 6 doesn't
/// keep open, and leave the others to the next flush, which lets each go, with the grant written
/// first only where a record read then shows a swap that still needs the provider. One whose
/// record can't be read now holds up no other: its error is returned once the rest had their turn.
/// Safe to run again.
pub(crate) async fn settle_requests(app: &mut Paykit) -> Result<(), WalletError> {
    let mut unread = None;
    for queued in app.app().queued_messages(PROTOCOL).await? {
        if !is_request(&queued.kind) || !from_restore(app, &queued).await? {
            continue;
        }
        match still_open(app, &queued.to, &queued.hash).await {
            Ok(true) => {}
            Ok(false) => {
                withdraw(app, &queued.hash).await?;
                continue;
            }
            Err(error) if waits_after(&error) => {
                unread.get_or_insert(error);
                continue;
            }
            Err(error) => return Err(error),
        }
        // It waits as one made here does, so a grant that can't be written now holds up
        // nothing but the request. Both marks go first: a stop at any step after leaves it
        // the restore's, to be settled again.
        let swap = app.app_mut();
        let marks = [
            LocalWrite::Put {
                key: waiting_key(&queued.hash),
                value: vec![RESTORED],
            },
            LocalWrite::Put {
                key: carried_key(&queued.hash),
                value: Vec::new(),
            },
        ];
        swap.protocol_commit(PROTOCOL, &marks).await?;
        swap.hold_message(PROTOCOL, &queued.msg_id).await?;
        swap.release_restore_hold(PROTOCOL, &queued.msg_id, ReplyGrantOnRelease::Withheld)
            .await?;
        let settled = LocalWrite::Delete {
            key: carried_key(&queued.hash),
        };
        swap.protocol_commit(PROTOCOL, &[settled]).await?;
    }
    unread.map_or(Ok(()), Err)
}

/// Whether a request whose grant failed with `error` waits for the next flush.
fn waits_after(error: &WalletError) -> bool {
    matches!(
        error,
        WalletError::RetryLater { .. }
            | WalletError::OutcomeUnknown { .. }
            | WalletError::NotSent { .. }
    )
}

/// A status request as kept before it was sent.
struct StatusRequest {
    quote_id: String,
    created_at_ms: u64,
}

fn status_request(kept: &[u8]) -> Option<StatusRequest> {
    let kept: KeptMessage = serde_json::from_slice(kept).ok()?;
    let message = Message::parse(&unb64(&kept.msg).ok()?, &[]).ok()?;
    if message.kind != "swap.status_request" {
        return None;
    }
    Some(StatusRequest {
        quote_id: message.body.get("quote_id")?.as_str()?.to_owned(),
        created_at_ms: message.created_at_ms,
    })
}

/// The status request `hash` as the wallet keeps it; `None` for a listing request.
async fn kept_status_request(
    app: &Paykit,
    hash: &[u8; 32],
) -> Result<Option<StatusRequest>, WalletError> {
    Ok(app
        .app()
        .protocol_get(PROTOCOL, &sent_key(hash))
        .await?
        .as_deref()
        .and_then(status_request))
}

/// Whether the wallet holds the request `hash` to `provider` with no answer to it yet: its
/// first answer closes a request, and an answer to one nothing holds has no effect.
async fn unanswered(app: &Paykit, provider: &[u8; 32], hash: &[u8; 32]) -> Result<bool, AppError> {
    let swap = app.app();
    let held = swap
        .protocol_get(PROTOCOL, &client::held_key(hash))
        .await?
        .and_then(|held| serde_json::from_slice::<Held>(&held).ok());
    // A slot taken keeps an empty value, so it still shows the answer came.
    Ok(held.is_some_and(|held| held.provider == b64(provider))
        && swap
            .protocol_get(PROTOCOL, &client::answer_key(hash, Role::Answer))
            .await?
            .is_none())
}

/// Whether Section 6 ("What the owner keeps from its inbox") keeps the held request `hash` to
/// `provider` open: the wallet still holds it, and for a status request, its swap's record.
async fn still_open(
    app: &mut Paykit,
    provider: &[u8; 32],
    hash: &[u8; 32],
) -> Result<bool, WalletError> {
    if !unanswered(app, provider, hash).await? {
        return Ok(false);
    }
    let Some(request) = kept_status_request(app, hash).await? else {
        return Ok(true);
    };
    let Some((read, now_ms)) = read_now(app, provider, &request.quote_id).await? else {
        return Ok(true);
    };
    let after_final = made_after(app, &read, hash).await?;
    let mut newest = true;
    for (key, kept) in app.app().protocol_scan(PROTOCOL, SENT_PREFIX).await? {
        let Some(other) = status_request(&kept).filter(|o| o.quote_id == request.quote_id) else {
            continue;
        };
        let Some(of) = key
            .strip_prefix(SENT_PREFIX)
            .and_then(|hash| std::str::from_utf8(hash).ok())
            .and_then(unhex)
        else {
            continue;
        };
        // One made after the end is newer than one from before it, whatever the clock said, and
        // two made in the same millisecond go by their hashes, so one of them is the newest.
        let other_after = made_after(app, &read, &of).await?;
        if (other_after, other.created_at_ms, &of) > (after_final, request.created_at_ms, hash) {
            newest &= !unanswered(app, provider, &of).await?;
        }
    }
    Ok(keeps_open(&read, after_final, newest, now_ms))
}

/// Whether a record read now shows a swap that still needs the provider `queued` goes to: the
/// status request's own swap, or any with the provider for a listing.
async fn shows_need(app: &mut Paykit, queued: &QueuedMessage) -> Result<bool, WalletError> {
    let provider = &queued.to;
    let quotes = if queued.kind == "swap.status_request" {
        kept_status_request(app, &queued.hash)
            .await?
            .map(|request| request.quote_id)
            .into_iter()
            .collect()
    } else {
        app.app()
            .records_of(collection::SWAPS)
            .await?
            .iter()
            .filter_map(|record| match &record.content {
                RecordContent::Value(json) => crate::swap::known_record(json),
                _ => None,
            })
            .filter(|record| {
                record.compacted.is_none() && pubky_key(&record.provider).ok() == Some(*provider)
            })
            .map(|record| record.quote_id)
            .collect::<Vec<_>>()
    };
    for quote_id in quotes {
        let Some((read, now_ms)) = read_now(app, provider, &quote_id).await? else {
            continue;
        };
        // The claim is read only where it decides.
        let [quiet, spent, done] = [Claim::Quiet, Claim::MaybeSpent, Claim::Done]
            .map(|claim| needs_provider(&read, claim, now_ms));
        let needs = if quiet == spent && spent == done {
            quiet
        } else {
            needs_provider(&read, claim_now(app, provider, &quote_id).await?, now_ms)
        };
        if needs {
            return Ok(true);
        }
    }
    Ok(false)
}

/// What the swap's claim shows of its lockup's spend (Section 6).
#[derive(Clone, Copy)]
enum Claim {
    /// No attempt on it is open or of unknown outcome.
    Quiet,
    /// An attempt is, or its view may hide one, so a claim may have been broadcast ("Record
    /// before revealing").
    MaybeSpent,
    /// The spend has 6 confirmations ("One driver").
    Done,
}

/// The swap's claim, read now, with what the wallet keeps of the claims before it: a service
/// may have deleted one and another app started it anew, or a provider loss may have taken it
/// (Dispatch spec 12.6). A spend seen confirmed stays one, and an earlier attempt that may have
/// broadcast one still may have.
async fn claim_now(
    app: &mut Paykit,
    provider: &[u8; 32],
    quote_id: &str,
) -> Result<Claim, WalletError> {
    let quote = uuid_bytes(quote_id).ok_or_else(|| WalletError::invalid("quote_id"))?;
    let key = app.app().blind(&collection::claim_input(provider, &quote));
    let read = app.app_mut().read_claim(&key).await?;
    let Some(kept) = app.app().claim_evidence(&key).await? else {
        return Ok(Claim::Quiet);
    };
    let doubt = app.app().claim_doubt(&key).await?.unwrap_or_default();
    let unresolved = |view: &ClaimView| {
        let open = |a: &AttemptView| matches!(a.outcome, Outcome::Open | Outcome::Unknown);
        view.divergent || view.next_possibly_duplicate || view.attempts.iter().any(open)
    };
    // An entry a removed app wrote once it was distrusted proves neither an end nor a failure
    // (Dispatch spec 12.2 step 3).
    Ok(if doubt.after_distrust {
        Claim::MaybeSpent
    } else if kept.view.status == ClaimStatus::Settled {
        // The wallet keeps this view, whatever a claim started anew shows.
        Claim::Done
    } else if doubt.doubtful()
        || unresolved(&kept.view)
        || read.is_some_and(|read| unresolved(&read.view))
    {
        Claim::MaybeSpent
    } else {
        Claim::Quiet
    })
}

/// A swap's record as the Dispatch holds it now.
pub(crate) struct ReadNow {
    pub(crate) record: SwapRecord,
    /// Its missing members prove nothing: its current write is an upload after a provider
    /// loss, or uploads conflict with it.
    pub(crate) upload: bool,
    /// Uploads conflict with it, and stand until a newer write.
    pub(crate) conflicting: bool,
}

/// The record of the swap of `quote_id`, read now: `None` when there is none, or when the
/// Dispatch's current write isn't one the wallet can read and trust, which is no evidence.
/// With it comes the service time to judge it at, as [`crate::swap::fresh_at`] answers.
pub(crate) async fn read_now(
    app: &mut Paykit,
    provider: &[u8; 32],
    quote_id: &str,
) -> Result<Option<(ReadNow, u64)>, WalletError> {
    let target = target(provider, quote_id)?;
    let before = app.app().highest_service_time();
    let mut held = served(app, &target).await?;
    let at_ms = app.app().highest_service_time();
    if closed_while_read(held.as_ref(), before, at_ms) {
        held = served(app, &target).await?;
    }
    let Some(held) = held else {
        return Ok(None);
    };
    let Some(record) = trusted_record(&held) else {
        return Ok(None);
    };
    let read = ReadNow {
        upload: held.divergent || upload_current(app, &held).await?,
        conflicting: held.divergent,
        record,
    };
    Ok(Some((read, at_ms.unwrap_or(0))))
}

/// One read of the record at `target`, for [`read_now`].
async fn served(
    app: &mut Paykit,
    target: &RecordTarget,
) -> Result<Option<SharedRecord>, WalletError> {
    Ok(match app.app_mut().read_record_fresh(target).await? {
        RecordRead::Fresh(held) => Some(held),
        // Before its upload after a provider loss, the wallet's own copy is what there is.
        RecordRead::Kept {
            reason: KeptReason::NotFound,
            record: Some(held),
        } => Some(held),
        RecordRead::Kept {
            reason: reason @ (KeptReason::Unreachable(_) | KeptReason::DispatchRefused { .. }),
            ..
        } => return Err(crate::swap::unread(reason)),
        RecordRead::Kept {
            reason: KeptReason::NotFound | KeptReason::Refused | KeptReason::Older(_),
            ..
        } => None,
        // Any other answer, such as one from before the write held or one that can't be
        // placed, says nothing of the record now: it is read again later, never taken as no
        // record.
        _ => {
            return Err(crate::swap::unread(KeptReason::Unreachable(
                "the Dispatch's answer says nothing of the record now".into(),
            )))
        }
    })
}

/// Whether what `held` shows is the current write as the wallet trusts it: nothing about it is
/// doubted or refused, and no other write stands at its version after a provider loss (Dispatch
/// spec 8.2, 12.2 step 3, 12.6).
fn relied_on(held: &SharedRecord) -> bool {
    !(held.doubtful || held.flagged || held.not_taken || held.different_write_at_held_version)
}

/// Whether the record is deleted for certain: a proven delete, with no conflicting copy beside
/// it.
pub(crate) fn deleted(held: &SharedRecord) -> bool {
    matches!(held.content, RecordContent::Deleted)
        && held.authenticated
        && relied_on(held)
        && !held.divergent
}

/// Whether a write over `held` may replace a copy that shows what this one lacks: conflicting
/// uploads are kept only until a newer write (Dispatch spec 12.6 step 3).
pub(crate) fn may_lack(held: &SharedRecord) -> bool {
    held.divergent || held.different_write_at_held_version
}

/// The swap record `held` carries, when an automatic step may rely on it: something dates its
/// write where a removed app made it (Dispatch spec 12.2 step 3), the wallet took the Dispatch's
/// current write (Dispatch spec 8.2), and it reads.
pub(crate) fn trusted_record(held: &SharedRecord) -> Option<SwapRecord> {
    if !relied_on(held) {
        return None;
    }
    let RecordContent::Value(json) = &held.content else {
        return None;
    };
    crate::swap::known_record(json)
}

impl ReadNow {
    /// A timeout pair an upload carries is final no longer: the swap may have been funded
    /// after all (Section 6, "Several devices"). A compacted copy stays final.
    fn pair_undone(&self) -> bool {
        self.record.compacted.is_none()
            && self.upload
            && self.record.unfunded
            && self.record.timed_out
            && !self.record.uploaded
    }

    /// Whether the record counts as disputed (Section 6, `disputed`): it is marked, or its
    /// copies conflict now. A compacted copy never does.
    fn disputed(&self) -> bool {
        self.record.compacted.is_none() && (self.conflicting || disputed(&self.record))
    }

    /// Whether the swap is final. A write over conflicting copies takes `final_at` back, so it
    /// dates no end while they stand.
    pub(crate) fn is_final(&self) -> bool {
        let taken_back = self.conflicting && self.record.compacted.is_none();
        self.record.final_at.is_some() && !self.pair_undone() && !taken_back
    }

    /// Whether the time to fund the recorded contract has passed (Section 5): from its
    /// acceptance, or its `created_at` when it came inside a status. `false` when the record
    /// doesn't tell.
    fn funding_deadline_passed(&self, now_ms: u64) -> bool {
        crate::swap::funding_deadline_ms(&self.record).is_some_and(|deadline| now_ms >= deadline)
    }
}

/// Whether Section 6 keeps a status request open, made `after_final` when the wallet had seen
/// the swap final, and `newest` of those the wallet keeps for the swap.
fn keeps_open(read: &ReadNow, after_final: bool, newest: bool, now_ms: u64) -> bool {
    let record = &read.record;
    if record.compacted.is_some() {
        return false;
    }
    if read.is_final() {
        // Such a record can still take a recovered contract, so its request outlives the end.
        let recoverable = record.user_resolved && !record.holds_contract();
        return newest && (recoverable || after_final);
    }
    let expired = record
        .quote
        .as_deref()
        .and_then(quote_of)
        .is_some_and(|quote| now_ms > quote.body.valid_until.saturating_mul(1000));
    newest || !expired
}

/// Whether `record` holds a timeout pair that no longer says nothing can pay the payee: it came
/// through a provider loss, or shows evidence of a funding, a claim or a payment (Section 6).
pub(crate) fn pair_doubted(record: &SwapRecord, upload: bool) -> bool {
    let seen = &record.observed;
    record.timed_out
        && (upload
            || record.uploaded
            || record.recovered == Some(true)
            || record.preimage.is_some()
            || seen.funding_txid.is_some()
            || seen.claim_txid.is_some())
}

/// Whether the record shows a swap that still needs its provider (Section 9.3, "Held
/// messages"), with its `claim` as read now.
fn needs_provider(read: &ReadNow, claim: Claim, now_ms: u64) -> bool {
    let record = &read.record;
    let claim_done = matches!(claim, Claim::Done);
    if record.compacted.is_some() {
        return false;
    }
    if read.disputed() {
        // Only evidence of payment, the lockup's spend or the user's word ends it, and only the
        // provider shows whether a submarine swap paid.
        let submarine = record.dir == Dir::Submarine;
        let unpaid = submarine && record.preimage.is_none();
        let open = match &record.paykit {
            Some(link) if link.attempt_id.is_some() => !read.is_final(),
            // The write over conflicting copies takes the user's mark back.
            Some(_) => read.conflicting,
            None => true,
        };
        // A contract recovered after the user's word ends only on evidence of its own, which the
        // record then shows as final.
        let resolved = record.user_resolved && record.recovered != Some(true);
        let ended = claim_done || read.is_final() || resolved || submarine && !unpaid;
        return !record.holds_contract() || !ended || unpaid && open;
    }
    if !record.holds_contract() {
        return !record.holds_refusal() && (read.upload || record.user_resolved);
    }
    let is_final = read.is_final();
    // Evidence of a funding reopens a swap with the timeout pair, whose flags stay. With none,
    // only its Paykit attempt keeps it from being final.
    let reopened = !is_final && pair_doubted(record, read.upload);
    let unfunded = record.unfunded && !reopened;
    // The owner's refund may have crossed the provider's payment, and only the provider's
    // answer shows the preimage.
    if record.dir == Dir::Submarine
        && record.preimage.is_none()
        && !unfunded
        && (claim_done || is_final)
    {
        return match &record.paykit {
            Some(link) => link.attempt_id.is_some() && !is_final,
            None => record.recovered == Some(true),
        };
    }
    // It counts only while no claim was possibly broadcast, and a claim's txid missing from an
    // uploaded record proves nothing.
    let failed_back = record.failed_back
        && matches!(claim, Claim::Quiet)
        && record.observed.claim_txid.is_none()
        && !read.upload
        && !record.uploaded
        && record.recovered != Some(true);
    let never_funded =
        !record.funding_may_have_started(read.upload) && read.funding_deadline_passed(now_ms);
    !(is_final || unfunded || failed_back || claim_done || never_funded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    const NOW_MS: u64 = 1_800_000_000_000;

    /// A live reverse record with a contract whose funding deadline doesn't read.
    fn read(change: Value) -> ReadNow {
        let kept = json!({"app_id": "", "sig": "", "msg": "", "cert": {}, "accepted_at": null});
        let mut record = json!({"v": 1, "provider": "", "dir": "reverse", "quote_id": "",
            "owner_ref": "", "contract": kept});
        for (key, value) in change.as_object().unwrap() {
            record[key] = value.clone();
        }
        ReadNow {
            record: serde_json::from_value(record).unwrap(),
            upload: false,
            conflicting: false,
        }
    }

    fn compacted() -> Value {
        json!({"quote": "", "commit": "", "contract": "x", "refusal": null, "valid_until": 0,
            "amount_sat": "1", "payment_hash": "", "provider_pubkey": null, "lock": null})
    }

    #[test]
    fn test_needs_provider_follows_the_record() {
        let final_at = "2026-12-18T12:00:00.000Z";
        let link = json!({"attempt_id": "x"});
        for (change, upload, claim, needs) in [
            (json!({}), false, Claim::Quiet, true),
            (json!({"final_at": final_at}), false, Claim::Quiet, false),
            (json!({"unfunded": true}), false, Claim::Quiet, false),
            (json!({"failed_back": true}), false, Claim::Quiet, false),
            // A claim may have been broadcast, or an upload can't show that none was.
            (json!({"failed_back": true}), false, Claim::MaybeSpent, true),
            (json!({"failed_back": true}), true, Claim::Quiet, true),
            // A rebuilt record lacks the claim's transaction too.
            (
                json!({"failed_back": true, "recovered": true}),
                false,
                Claim::Quiet,
                true,
            ),
            (
                json!({"failed_back": true, "uploaded": true}),
                false,
                Claim::Quiet,
                true,
            ),
            (
                json!({"compacted": compacted(), "contract": null}),
                true,
                Claim::Quiet,
                false,
            ),
            (json!({}), false, Claim::Done, false),
            // A timeout pair an upload carries proves nothing.
            (
                json!({"unfunded": true, "timed_out": true, "final_at": final_at}),
                true,
                Claim::Quiet,
                true,
            ),
            // Nor does one whose swap was reopened, its flags left as they were.
            (
                json!({"unfunded": true, "timed_out": true, "uploaded": true}),
                false,
                Claim::Quiet,
                true,
            ),
            (
                json!({"unfunded": true, "timed_out": true, "paykit": link}),
                false,
                Claim::Quiet,
                false,
            ),
            // With no contract, only an upload can hide one.
            (json!({"contract": null}), false, Claim::Quiet, false),
            (json!({"contract": null}), true, Claim::Quiet, true),
            (
                json!({"contract": null, "user_resolved": true}),
                false,
                Claim::Quiet,
                true,
            ),
            // A refunded submarine swap whose preimage isn't known.
            (
                json!({"dir": "submarine", "paykit": link}),
                false,
                Claim::Done,
                true,
            ),
            (
                json!({"dir": "submarine", "paykit": link, "preimage": "x"}),
                false,
                Claim::Done,
                false,
            ),
            (
                json!({"dir": "submarine", "paykit": link, "final_at": final_at}),
                false,
                Claim::Done,
                false,
            ),
            (json!({"dir": "submarine"}), false, Claim::Done, false),
            (
                json!({"dir": "submarine", "recovered": true, "final_at": final_at}),
                false,
                Claim::Done,
                true,
            ),
            (
                json!({"dir": "submarine", "recovered": true, "unfunded": true}),
                false,
                Claim::Done,
                false,
            ),
            // Nothing a disputed record says ends it but the user's word, and with no contract one
            // may still come back.
            (
                json!({"disputed": true, "uploaded": true, "unfunded": true, "failed_back": true}),
                false,
                Claim::Quiet,
                true,
            ),
            (
                json!({"disputed": true, "uploaded": true, "user_resolved": true}),
                false,
                Claim::Quiet,
                false,
            ),
            // A contract recovered after the user's word ends on evidence of its own.
            (
                json!({"disputed": true, "recovered": true, "user_resolved": true}),
                false,
                Claim::Quiet,
                true,
            ),
            (
                json!({"disputed": true, "recovered": true, "user_resolved": true,
                    "final_at": final_at}),
                false,
                Claim::Quiet,
                false,
            ),
            // Final once the provider's refund confirmed.
            (
                json!({"disputed": true, "final_at": final_at}),
                false,
                Claim::Quiet,
                false,
            ),
            (
                json!({"disputed": true, "uploaded": true}),
                false,
                Claim::Done,
                false,
            ),
            (
                json!({"disputed": true, "contract": null, "user_resolved": true}),
                false,
                Claim::Quiet,
                true,
            ),
            (
                json!({"disputed": true, "dir": "submarine"}),
                false,
                Claim::Done,
                true,
            ),
            (
                json!({"disputed": true, "dir": "submarine", "preimage": "x"}),
                false,
                Claim::Quiet,
                false,
            ),
        ] {
            let mut read = read(change.clone());
            read.upload = upload;
            assert_eq!(needs_provider(&read, claim, NOW_MS), needs, "{change}");
        }
        // The user's mark that the swap pays no request lasts only until conflicting copies are
        // settled.
        let mut read =
            read(json!({"dir": "submarine", "paykit": {"attempt_id": null}, "disputed": true}));
        assert!(!needs_provider(&read, Claim::Done, NOW_MS));
        read.conflicting = true;
        assert!(needs_provider(&read, Claim::Done, NOW_MS));
    }

    #[test]
    fn test_end_seen_is_none_unless_the_swap_is_final() {
        let end = "2026-12-18T12:00:00.000Z";
        let pair = json!({"unfunded": true, "timed_out": true, "final_at": end});
        for (change, upload, seen) in [
            (json!({}), false, None),
            (json!({"final_at": end}), false, Some(end)),
            (json!({"final_at": end}), true, Some(end)),
            (pair.clone(), false, Some(end)),
            // The upload undoes the pair, and with it the end its `final_at` dates.
            (pair, true, None),
        ] {
            let mut read = read(change.clone());
            read.upload = upload;
            assert_eq!(end_seen(&read), seen.map(str::as_bytes), "{change}");
        }
        // The write over conflicting copies takes the end back, but a compacted one's.
        let mut read_of = read(json!({"final_at": end}));
        read_of.conflicting = true;
        assert_eq!(end_seen(&read_of), None);
        read_of.record.compacted = serde_json::from_value(compacted()).unwrap();
        assert_eq!(end_seen(&read_of), Some(end.as_bytes()));
        // Nor is a compacted one's timeout pair undone by an upload.
        read_of.upload = true;
        read_of.record.unfunded = true;
        read_of.record.timed_out = true;
        assert_eq!(end_seen(&read_of), Some(end.as_bytes()));
    }

    #[test]
    fn test_keeps_open_follows_the_record() {
        let end = json!({"final_at": "2026-12-18T12:00:00.000Z"});
        let resolved =
            json!({"final_at": end["final_at"], "user_resolved": true, "contract": null});
        for (change, after_final, newest, open) in [
            (json!({}), false, false, true),
            (json!({"compacted": compacted()}), true, true, false),
            (end.clone(), false, true, false),
            (end.clone(), true, true, true),
            (end, true, false, false),
            (resolved.clone(), false, true, true),
            (resolved, false, false, false),
        ] {
            let kept = keeps_open(&read(change.clone()), after_final, newest, NOW_MS);
            assert_eq!(kept, open, "{change} after the end: {after_final}");
        }
    }
}
