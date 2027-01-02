//! Contacts, and the lists that say who may write to the user (Dispatch spec 7).

use paykit_sdk::{KeptPeer, PeerAnswer};
use pubky_dispatch_client::client::answers::{AllowList, Flagged, InviteCodeStatus};
use pubky_dispatch_core::admission::{PeerEntry, ReplyGrant, ReplyOrigin};
use serde::Serialize;

use super::error::ErrorView;
use crate::error::WalletError;
use crate::input::{bytes_text, pubky_id_text, WholeNumber};
use crate::refusals::Refusals;

/// Whether the user keeps a contact: `Kept`, `Blocked`, `NotKept`, or `Unknown` until the lists are
/// read again ([`KeptPeer`]).
pub fn kept_peer(kept: KeptPeer) -> &'static str {
    match kept {
        KeptPeer::Kept => "Kept",
        KeptPeer::Blocked => "Blocked",
        KeptPeer::NotKept => "NotKept",
        KeptPeer::Unknown => "Unknown",
    }
}

/// The Pubky IDs of `peers`, such as those the user blocks, in their order.
pub fn pubky_ids<'a>(peers: impl IntoIterator<Item = &'a [u8; 32]>) -> Vec<String> {
    peers.into_iter().map(pubky_id_text).collect()
}

/// What a call for several contacts came to for one of them.
#[derive(Serialize)]
pub struct PeerAnswerView {
    /// The contact's Pubky ID.
    pub peer: String,
    /// `null` once it is done for this contact, else why it isn't known to be.
    pub error: Option<ErrorView>,
}

impl PeerAnswerView {
    /// The view of `answer`, whose refusal `refusals` keeps if a user may confirm it.
    pub fn new(answer: PeerAnswer, refusals: &mut Refusals) -> Self {
        // A request that may have written the contact is kept, so an error that names no kept batch
        // wrote nothing.
        let error = answer.answer.err();
        let error = error.map(|error| WalletError::from(error).before_the_call_wrote());
        Self {
            peer: pubky_id_text(&answer.peer),
            error: error.map(|error| ErrorView::new(&error, refusals)),
        }
    }
}

/// The lists of the user's Dispatch (Dispatch wire 7.4.6).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AllowListView {
    /// Who may write to the user.
    pub peers: Vec<AllowedPeerView>,
    /// The Pubky IDs the user blocks.
    pub deny: Vec<String>,
    /// Senders that often went over their rate limits.
    pub flagged: Vec<FlaggedSenderView>,
    /// The invite codes that can still be used.
    pub invite_codes: Vec<InviteCodeView>,
}

impl From<AllowList> for AllowListView {
    fn from(list: AllowList) -> Self {
        Self {
            peers: list.peers.into_iter().map(Into::into).collect(),
            deny: pubky_ids(&list.deny),
            flagged: list.flagged.into_iter().map(Into::into).collect(),
            invite_codes: list.invite_codes.into_iter().map(Into::into).collect(),
        }
    }
}

/// Someone who may write to the user.
#[derive(Serialize)]
pub struct AllowedPeerView {
    /// The Pubky ID.
    pub pubky: String,
    /// Whether the user keeps them as a contact.
    pub kept: bool,
    /// The grant to reply to the user, if there is one.
    pub reply: Option<ReplyGrantView>,
}

impl From<PeerEntry> for AllowedPeerView {
    fn from(peer: PeerEntry) -> Self {
        Self {
            pubky: pubky_id_text(&peer.pubky),
            kept: peer.kept,
            reply: peer.reply.map(Into::into),
        }
    }
}

/// A grant to reply.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplyGrantView {
    /// What gave it.
    pub origin: ReplyOriginView,
    /// When it was given, in Unix milliseconds.
    pub at_ms: WholeNumber,
    /// When a message last used it, if one did.
    pub last_used_ms: Option<WholeNumber>,
}

impl From<ReplyGrant> for ReplyGrantView {
    fn from(grant: ReplyGrant) -> Self {
        Self {
            origin: match grant.origin {
                ReplyOrigin::App(app_id) => ReplyOriginView::App {
                    app_id: bytes_text(&app_id),
                },
                ReplyOrigin::Invite(code_hash) => ReplyOriginView::Invite {
                    code_hash: bytes_text(&code_hash),
                },
            },
            at_ms: grant.at.into(),
            last_used_ms: grant.last_used.map(Into::into),
        }
    }
}

/// What gave a grant to reply.
#[derive(Serialize)]
#[serde(tag = "kind", rename_all_fields = "camelCase")]
pub enum ReplyOriginView {
    /// An app of the user.
    App {
        /// Its App ID.
        app_id: String,
    },
    /// An invite code the sender used.
    Invite {
        /// The code's hash.
        code_hash: String,
    },
}

/// A sender that often went over its rate limits.
#[derive(Serialize)]
pub struct FlaggedSenderView {
    /// The Pubky ID.
    pub pubky: String,
    /// How often.
    pub hits: WholeNumber,
}

impl From<Flagged> for FlaggedSenderView {
    fn from(flagged: Flagged) -> Self {
        Self {
            pubky: pubky_id_text(&flagged.pubky),
            hits: flagged.hits.into(),
        }
    }
}

/// An invite code that can still be used.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InviteCodeView {
    /// The code's hash.
    pub code_hash: String,
    /// When it expires, in Unix milliseconds.
    pub expires_at_ms: WholeNumber,
    /// How often it can be used in all.
    pub max_uses: WholeNumber,
    /// How often it was used.
    pub uses: WholeNumber,
    /// The App ID of the user's app that made it.
    pub written_by: String,
}

impl From<InviteCodeStatus> for InviteCodeView {
    fn from(code: InviteCodeStatus) -> Self {
        Self {
            code_hash: bytes_text(&code.code_hash),
            expires_at_ms: code.expires_at.into(),
            max_uses: code.max_uses.into(),
            uses: code.uses.into(),
            written_by: bytes_text(&code.written_by),
        }
    }
}
