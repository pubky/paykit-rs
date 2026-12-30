//! Contact management: allow lists, kept contacts, reply grants, and blocking
//! (Dispatch spec 7; Paykit spec 8.1).

use crate::wallet::{Command, Job};
use crate::{fixed, NativeWallet, WalletError};
use paykit_sdk::PeersCall;
use pubky_dispatch_client::client::answers::{
    AllowList as ClientAllowList, Flagged, InviteCodeStatus as ClientInviteCodeStatus,
};
use pubky_dispatch_core::admission::{
    PeerEntry, ReplyGrant as CoreReplyGrant, ReplyOrigin as CoreReplyOrigin,
};
use std::collections::BTreeMap;

/// Whether the user keeps an identity as a contact, as this device knows it
/// ([`NativeWallet::kept_peer`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum KeptPeer {
    /// The user keeps it (`keep_peer`) and doesn't block it.
    Kept,
    /// The user blocks it (`blocked_counterparties`), whether kept or not.
    Blocked,
    /// The user doesn't keep it: it was never added, or it was removed, here or on another of the
    /// user's devices. One that another device has added since can still be told so until a
    /// `receive` has read that. Also one whose addition here didn't go through (`keep_peer`
    /// failed).
    NotKept,
    /// Not kept as far as this device knows, but it can't tell until it has read the lists again,
    /// which a `receive` does, such as after a restore or a provider loss, once the last read is
    /// ten minutes old, after a read that was due failed, or until an unblock of the user's arrived.
    /// Leave the contact as it was. A wallet without `paykit_contacts` never reads the lists, and
    /// knows only the contacts it added itself.
    Unknown,
}

impl From<paykit_sdk::KeptPeer> for KeptPeer {
    fn from(kept: paykit_sdk::KeptPeer) -> Self {
        match kept {
            paykit_sdk::KeptPeer::Kept => Self::Kept,
            paykit_sdk::KeptPeer::Blocked => Self::Blocked,
            paykit_sdk::KeptPeer::NotKept => Self::NotKept,
            paykit_sdk::KeptPeer::Unknown => Self::Unknown,
        }
    }
}

/// What a call for several contacts came to for one of them ([`NativeWallet::keep_peers`],
/// [`NativeWallet::remove_peers`]).
#[derive(Debug, uniffi::Record)]
pub struct PeerAnswer {
    /// The contact, as the call named it.
    pub peer: Vec<u8>,
    /// None once it is done for this contact, else why it isn't known to be, as the call for it
    /// alone would fail.
    ///
    /// `OutcomeUnknown`, `Storage`, `Recovery` and `Closed` can mean that it was applied: its
    /// answer is missing, or the wallet stopped before it could tell. With any other error it
    /// wasn't. After a whole `receive` (neither `more` nor `stopped`) that reports no
    /// `KeptBatchesWaiting`, ask [`NativeWallet::kept_peer`] what to show, and again after the next
    /// one while it says `Unknown`. Call again for the contacts whose change the user still wants.
    pub error: Option<WalletError>,
}

/// The error of a contact's answer ([`paykit_sdk::PeerAnswer::answer`]). A request that may have
/// written the contact is kept, so one that left no batch wrote nothing of it, as the read of the
/// lists before a removal.
pub(crate) fn why_not(error: paykit_sdk::PaykitError) -> WalletError {
    WalletError::from(error).before_the_call_wrote()
}

impl NativeWallet {
    /// Make the call that `call` returns for `peers` ([`NativeWallet::in_turns`]). What the
    /// earlier turns did keeps its answers when a later one fails, and so does an entry that names
    /// no identity: each contact the call didn't get to then has that error. A turn that fails wrote
    /// nothing ([`Paykit::peers_turn`]), so that error never says that a contact may have been
    /// written ([`why_not`]).
    ///
    /// [`Paykit::peers_turn`]: paykit_sdk::Paykit::peers_turn
    async fn for_peers(
        &self,
        peers: Vec<Vec<u8>>,
        call: fn(&[[u8; 32]]) -> PeersCall,
        command: fn(Job) -> Command,
    ) -> Result<Vec<PeerAnswer>, WalletError> {
        let identity = |peer: &Vec<u8>| <[u8; 32]>::try_from(peer.as_slice()).ok();
        let valid: Vec<_> = peers.iter().filter_map(identity).collect();
        // A turn ended in the middle names no answers: its contacts have the error.
        let none_decided = |_: &PeersCall| Vec::new();
        let (done, stopped) = self
            .in_turns(
                valid.len() < peers.len(),
                call(&valid),
                PeersCall::is_done,
                none_decided,
                |app, call| Box::pin(app.peers_turn(call)),
                command,
            )
            .await
            .map_err(WalletError::before_the_call_wrote)?;
        let stopped = stopped.map(WalletError::before_the_call_wrote);
        let error = |done: paykit_sdk::PeerAnswer| done.answer.err().map(why_not);
        let done = done.into_iter().flatten();
        let done: BTreeMap<_, _> = done.map(|one| (one.peer, error(one))).collect();
        let answer = |peer: Vec<u8>| PeerAnswer {
            error: match identity(&peer) {
                Some(identity) => done.get(&identity).unwrap_or(&stopped).clone(),
                None => Some(WalletError::invalid("peer identity")),
            },
            peer,
        };
        Ok(peers.into_iter().map(answer).collect())
    }
}

/// Who first granted a peer's current reply admission (Dispatch wire 7.4.6).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum ReplyOrigin {
    /// The 16-byte App ID that granted reply access.
    App {
        /// The granting App ID.
        app_id: Vec<u8>,
    },
    /// The 32-byte hash of the invitation code redeemed to grant reply access.
    Invite {
        /// The redeemed invitation code hash.
        code_hash: Vec<u8>,
    },
}

impl From<CoreReplyOrigin> for ReplyOrigin {
    fn from(origin: CoreReplyOrigin) -> Self {
        match origin {
            CoreReplyOrigin::App(app_id) => Self::App {
                app_id: app_id.into(),
            },
            CoreReplyOrigin::Invite(code_hash) => Self::Invite {
                code_hash: code_hash.into(),
            },
        }
    }
}

/// One continuous grant of reply access to a peer (Dispatch wire 7.4.6).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct ReplyGrant {
    /// Who originally granted reply access.
    pub origin: ReplyOrigin,
    /// When the grant was created, in Unix milliseconds.
    pub at_ms: u64,
    /// When an inbox append last used the grant, in Unix milliseconds, if any.
    pub last_used_ms: Option<u64>,
}

impl From<CoreReplyGrant> for ReplyGrant {
    fn from(grant: CoreReplyGrant) -> Self {
        Self {
            origin: grant.origin.into(),
            at_ms: grant.at,
            last_used_ms: grant.last_used,
        }
    }
}

/// One admitted peer in the Dispatch allow list (Dispatch wire 7.4.6).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct AllowedPeer {
    /// The peer's 32-byte identity key.
    pub pubky: Vec<u8>,
    /// Whether a managing app explicitly kept the peer (`keep_peer`).
    pub kept: bool,
    /// The peer's current reply grant, when one exists (`allow_connect` / invitation).
    pub reply: Option<ReplyGrant>,
}

impl From<PeerEntry> for AllowedPeer {
    fn from(entry: PeerEntry) -> Self {
        Self {
            pubky: entry.pubky.into(),
            kept: entry.kept,
            reply: entry.reply.map(Into::into),
        }
    }
}

/// A sender flagged for repeatedly hitting rate limits (Dispatch wire 7.4.6).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct FlaggedSender {
    /// The sender's 32-byte identity key.
    pub pubky: Vec<u8>,
    /// How many times the sender hit a rate limit.
    pub hits: u64,
}

impl From<Flagged> for FlaggedSender {
    fn from(flagged: Flagged) -> Self {
        Self {
            pubky: flagged.pubky.into(),
            hits: flagged.hits,
        }
    }
}

/// A live invitation code in the Dispatch allow list (Dispatch wire 7.4.6).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct InviteCodeStatus {
    /// The 32-byte hash of the invitation code.
    pub code_hash: Vec<u8>,
    /// When the code expires, in Unix milliseconds.
    pub expires_at_ms: u64,
    /// Maximum permitted redemptions.
    pub max_uses: u64,
    /// Redemptions used so far.
    pub uses: u64,
    /// The 16-byte App ID that registered the code.
    pub written_by: Vec<u8>,
}

impl From<ClientInviteCodeStatus> for InviteCodeStatus {
    fn from(code: ClientInviteCodeStatus) -> Self {
        Self {
            code_hash: code.code_hash.into(),
            expires_at_ms: code.expires_at,
            max_uses: code.max_uses,
            uses: code.uses,
            written_by: code.written_by.into(),
        }
    }
}

/// The Dispatch admission lists from `GET /allow` (Dispatch spec 7; Dispatch wire 7.4.6).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct AllowList {
    /// Peers holding at least one admission reason (`kept` or `reply`), in encoded Pubky ID order.
    pub peers: Vec<AllowedPeer>,
    /// Blocked 32-byte identity keys on the deny list.
    pub deny: Vec<Vec<u8>>,
    /// Senders flagged for hitting rate limits.
    pub flagged: Vec<FlaggedSender>,
    /// Live invitation codes.
    pub invite_codes: Vec<InviteCodeStatus>,
}

impl From<ClientAllowList> for AllowList {
    fn from(list: ClientAllowList) -> Self {
        Self {
            peers: list.peers.into_iter().map(Into::into).collect(),
            deny: list.deny.into_iter().map(Into::into).collect(),
            flagged: list.flagged.into_iter().map(Into::into).collect(),
            invite_codes: list.invite_codes.into_iter().map(Into::into).collect(),
        }
    }
}

#[uniffi::export]
impl NativeWallet {
    /// Fetch the signed Dispatch admission lists (`GET /allow`, requires `paykit_contacts` /
    /// `lists.read`) with Paykit's effective deny list, including owed provider-loss deny
    /// entries and pending local block/unblock changes (Dispatch spec 7; Paykit spec 8.1).
    pub async fn allow_list(&self) -> Result<AllowList, WalletError> {
        self.with_wallet(|app| Box::pin(async move { Ok(app.allow_list().await?.into()) }))
            .await
    }

    /// The identities the user has blocked, sorted: local, as last read, with no network request.
    /// A `receive` reads the list again once it is due; for a fresh answer use `allow_list`. An
    /// app without `paykit_contacts` knows of no block (Paykit spec 8.1).
    pub async fn blocked_counterparties(&self) -> Result<Vec<Vec<u8>>, WalletError> {
        self.read_wallet(|app| {
            Box::pin(async move {
                let blocked = app.blocked_counterparties().await?;
                Ok(blocked.into_iter().map(Into::into).collect())
            })
        })
        .await
    }

    /// Check locally whether a message that names `counterparty` as its sender waits to be
    /// judged, which holds back every automatic payment to them (Paykit spec 8.1, "Messages not
    /// judged yet"), or a Payment Request of theirs is stored that the wallet still means to
    /// record, which holds back none. Ask it before starting an Allowance for them: a request
    /// that waits, sent before the Allowance, would be paid under it once recorded. It asks no
    /// service and knows only the messages already read: call `receive` first. A `true` asks
    /// the user nothing and ends with a later `receive`.
    pub async fn has_unjudged_message_from(
        &self,
        counterparty: Vec<u8>,
    ) -> Result<bool, WalletError> {
        let identity = fixed(counterparty, "counterparty identity")?;
        self.read_wallet(move |app| {
            Box::pin(async move { Ok(app.has_unjudged_message_from(&identity).await?) })
        })
        .await
    }

    /// Check locally whether `peer` is currently admitted (kept or holding a reply grant) and
    /// not denied under Paykit's effective block state, including pending local blocks and
    /// provider-loss deny entries (Dispatch spec 7; Paykit spec 8.1).
    pub async fn admits(&self, peer: Vec<u8>) -> Result<bool, WalletError> {
        let identity = fixed(peer, "peer identity")?;
        self.read_wallet(move |app| Box::pin(async move { Ok(app.admits(&identity).await?) }))
            .await
    }

    /// Whether the user keeps `peer` as a contact (`keep_peer`), as this device knows it
    /// (Dispatch spec 7; Paykit spec 8.1). It asks no service, so what another of the user's
    /// devices changed counts from the `receive` that reads it.
    ///
    /// `admits` doesn't tell this. It can stay `true` after `remove_kept_peer`, since a message to
    /// the peer adds a reply grant.
    pub async fn kept_peer(&self, peer: Vec<u8>) -> Result<KeptPeer, WalletError> {
        let identity = fixed(peer, "peer identity")?;
        self.read_wallet(move |app| {
            Box::pin(async move { Ok(app.kept_peer(&identity).await?.into()) })
        })
        .await
    }

    /// Add `peer` as a contact: explicitly keep it on the allow list (`allow.put` with reason
    /// `kept`; Dispatch spec 7). The wallet then asks a contact that wasn't admitted before once,
    /// in the background, to send what was refused; nothing waits for that, and the call doesn't
    /// fail because of it (Paykit spec 9). Fails with `NeedsUser` and the code `scope_missing`
    /// without `paykit_manage_contacts` (Paykit spec 3.1). A restored wallet completes its
    /// required first read before writing (Dispatch spec 12.4). For several contacts, call
    /// [`NativeWallet::keep_peers`] once.
    pub async fn keep_peer(&self, peer: Vec<u8>) -> Result<(), WalletError> {
        let identity = fixed(peer, "peer identity")?;
        self.with_wallet_behind_sends(move |app| {
            Box::pin(async move { Ok(app.keep_peer(&identity).await?) })
        })
        .await
    }

    /// Add each of `peers` as a contact, as [`NativeWallet::keep_peer`] adds one: call it once
    /// for all of them, as after an import. The wallet writes eight in a request, sends up to four
    /// requests at the same time, and waits for no contact.
    ///
    /// Each entry gets its own answer, in the order given. One that can't be added, also one that
    /// names no identity (`InvalidInput`), keeps no other from being added. One named twice is
    /// added once. Call again for the contacts whose change the user still wants. What refuses the
    /// whole call, as `scope_missing` does, fails it. When the wallet can't go on after some have
    /// their answer, as when it is closed during the call, each of the others has that error. An
    /// addition the Dispatch didn't answer is an error too: it may have been applied, and otherwise
    /// goes again by itself. One that may have reached the Dispatch is dropped about 30 days after
    /// its first send (`KeptBatchDropped`).
    ///
    /// The requests sent together are one turn: another call, such as a payment or a `receive`,
    /// waits behind at most one turn each time it queues for the wallet. The first turn may send
    /// up to four earlier batches again before its own. A cancelled Kotlin coroutine leaves undone
    /// what the turn under way doesn't hold. A cancelled Swift task doesn't stop the call: the rest
    /// goes on, until the wallet is closed.
    pub async fn keep_peers(&self, peers: Vec<Vec<u8>>) -> Result<Vec<PeerAnswer>, WalletError> {
        self.for_peers(peers, PeersCall::keep, Command::CanWait)
            .await
    }

    /// Remove each of `peers` for the user: its `kept` reason and its `reply` grant, as
    /// [`NativeWallet::remove_kept_peer`] and [`NativeWallet::remove_reply`] do together, for all
    /// of them in one call, as when a profile is deleted. For more than four, the wallet as a rule
    /// reads the Dispatch's lists first and removes what is there, up to eight entries in a request:
    /// 200 contacts that are there for one reason take 26 requests, and 51 if each is there for
    /// both. One that isn't there is removed as well, and one that is blocked stays blocked.
    ///
    /// The answers are as for [`NativeWallet::keep_peers`]. While the Dispatch can't be reached,
    /// that first read fails: so does the call then, with nothing removed or kept to go later and an
    /// error other than `OutcomeUnknown`, and the host makes it again. Four or fewer are removed
    /// without that read, and a removal that got no answer can go later by itself.
    pub async fn remove_peers(&self, peers: Vec<Vec<u8>>) -> Result<Vec<PeerAnswer>, WalletError> {
        self.for_peers(peers, PeersCall::remove, Command::Run).await
    }

    /// Remove the explicit `kept` admission reason for `peer` (`allow.delete` with reason
    /// `kept`; Dispatch spec 7). Any reply grant the peer holds stays until removed with
    /// `remove_reply`. Needs `paykit_manage_contacts` and completes a restored wallet's first
    /// read, as `keep_peer` does.
    pub async fn remove_kept_peer(&self, peer: Vec<u8>) -> Result<(), WalletError> {
        let identity = fixed(peer, "peer identity")?;
        self.with_wallet(move |app| {
            Box::pin(async move {
                Ok(app
                    .manage_contacts()
                    .await?
                    .remove_kept_peer(&identity)
                    .await?)
            })
        })
        .await
    }

    /// Remove the `reply` grant for `peer` (`allow.delete` with reason `reply`; Dispatch spec
    /// 7). Any explicit `kept` reason the peer holds stays until removed with
    /// `remove_kept_peer`. Needs `paykit_manage_contacts` and completes a restored wallet's
    /// first read, as `keep_peer` does.
    pub async fn remove_reply(&self, peer: Vec<u8>) -> Result<(), WalletError> {
        let identity = fixed(peer, "peer identity")?;
        self.with_wallet(move |app| {
            Box::pin(async move { Ok(app.manage_contacts().await?.remove_reply(&identity).await?) })
        })
        .await
    }

    /// Block `peer` on the deny list and update Paykit's local block state and automatic
    /// payment pause (requires `paykit_manage_contacts`; Paykit spec 8.1, Dispatch spec 7).
    pub async fn block(&self, peer: Vec<u8>) -> Result<(), WalletError> {
        let identity = fixed(peer, "peer identity")?;
        self.with_wallet(move |app| Box::pin(async move { Ok(app.block(&identity).await?) }))
            .await
    }

    /// Unblock `peer`, raising the shared block floor first for payers before removing the
    /// deny entry (requires `paykit_manage_contacts`; Paykit spec 8.1, Dispatch spec 7).
    pub async fn unblock(&self, peer: Vec<u8>) -> Result<(), WalletError> {
        let identity = fixed(peer, "peer identity")?;
        self.with_wallet(move |app| Box::pin(async move { Ok(app.unblock(&identity).await?) }))
            .await
    }
}
