//! What a read of the feed did ([`ReceiveSummary`]).

use paykit_sdk::{DivergentRecord, HeldMessages, ReceiveSummary};
use pubky_dispatch_client::app::HeldCursor;
use serde::Serialize;

use super::event::EventView;
use super::refusal::RefusalView;
use crate::input::{bytes_text, WholeNumber};
use crate::refusals::Refusals;

/// The report of one read of the feed.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReceiveReportView {
    /// The generation of the feed.
    pub generation: WholeNumber,
    /// The position reached in it.
    pub sequence: WholeNumber,
    /// Whether the read stopped at something that needs attention. Reading again does nothing until
    /// that is dealt with.
    pub stopped: bool,
    /// Whether there is more to read now.
    pub more: bool,
    /// Where the service's cursor stands beside the wallet's, if the read showed it.
    pub held_cursor: Option<CursorView>,
    /// How many senders with a waiting message are still looked up.
    pub senders_awaited: WholeNumber,
    /// What happened, in order.
    pub events: Vec<EventView>,
    /// The IDs of the messages received.
    pub applied: Vec<String>,
    /// The messages a restore held.
    pub held_messages: HeldMessagesView,
    /// How many requests to send a message again were answered or made.
    pub resends: WholeNumber,
    /// Why the wallet can't ask contacts to send again what it lost, if it can't.
    pub resend_refused: Option<RefusalView>,
    /// Whether the wallet's records aren't all listed yet. The next read goes on with them.
    pub records_unlisted: bool,
    /// Whether the wallet waits for keys its signer stores when it is next online.
    pub scope_keys_awaited: bool,
    /// The data epochs of the keys that stored messages wait for.
    pub key_epochs_awaited: Vec<WholeNumber>,
    /// Whether the account is gone at this Dispatch.
    pub account_gone: bool,
    /// The records this read paused until the user confirms them.
    pub divergent: Vec<DivergenceView>,
    /// Why the app's record couldn't be brought up to date, in fixed words to show.
    pub app_record_owed: Option<String>,
}

impl ReceiveReportView {
    /// The view of `summary`, whose refusal `refusals` keeps if a user may confirm it.
    pub fn new(summary: ReceiveSummary, refusals: &mut Refusals) -> Self {
        let report = summary.report;
        Self {
            generation: report.cursor.generation.into(),
            sequence: report.cursor.seq.into(),
            stopped: report.stopped,
            more: report.more,
            held_cursor: report.held_cursor.map(Into::into),
            senders_awaited: report.senders_awaited.into(),
            events: report.events.into_iter().map(Into::into).collect(),
            applied: summary.applied,
            held_messages: summary.held_messages.into(),
            resends: summary.resends.into(),
            resend_refused: summary
                .resend_refused
                .map(|refusal| RefusalView::new(&refusal.into(), refusals)),
            // Its text can quote what a server said.
            records_unlisted: summary.records_unlisted.is_some(),
            scope_keys_awaited: summary.scope_keys_awaited,
            key_epochs_awaited: summary
                .key_epochs_awaited
                .into_iter()
                .map(Into::into)
                .collect(),
            account_gone: summary.account_gone,
            divergent: summary.divergent.into_iter().map(Into::into).collect(),
            app_record_owed: summary.app_record_owed,
        }
    }
}

/// Where the service's cursor stands beside the wallet's (Dispatch spec 8.3).
#[derive(Serialize)]
#[serde(tag = "kind")]
pub enum CursorView {
    /// At the wallet's or behind it.
    Clean,
    /// Ahead: another copy of the app read entries this one doesn't have.
    Ahead {
        /// The position the service holds.
        held: WholeNumber,
        /// The wallet's.
        position: WholeNumber,
    },
    /// It can't be told.
    Unknown,
    /// A status this version doesn't know.
    Other,
}

impl From<HeldCursor> for CursorView {
    fn from(cursor: HeldCursor) -> Self {
        match cursor {
            HeldCursor::Clean => Self::Clean,
            HeldCursor::Ahead { held, position, .. } => Self::Ahead {
                held: held.into(),
                position: position.into(),
            },
            HeldCursor::Unknown => Self::Unknown,
            _ => Self::Other,
        }
    }
}

/// How many messages a restore held, and what this read did with them (Paykit spec 7.2).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HeldMessagesView {
    /// How many it released.
    pub released: u32,
    /// How many it withdrew.
    pub withdrawn: u32,
    /// How many are still held, `null` if that couldn't be read.
    pub still_held: Option<u32>,
}

impl From<HeldMessages> for HeldMessagesView {
    fn from(held: HeldMessages) -> Self {
        Self {
            released: held.released,
            withdrawn: held.withdrawn,
            still_held: held.still_held,
        }
    }
}

/// A record the wallet has two versions of (Paykit spec 6).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DivergenceView {
    /// The record's key.
    pub record: String,
    /// Its collection.
    pub collection: &'static str,
    /// Whether nothing is paid, accepted or credited on it until the user confirms it.
    pub paused: bool,
    /// Whether it still diverges.
    pub divergent: bool,
    /// The version of the write shown, `null` for a record the wallet no longer holds.
    pub version: Option<VersionView>,
    /// Whether the other version may hold a credit this one lacks.
    pub may_hold_credit: bool,
    /// Whether it is confirmed, and messages for it are written at the next read.
    pub writes_waiting: bool,
}

impl From<DivergentRecord> for DivergenceView {
    fn from(record: DivergentRecord) -> Self {
        Self {
            record: bytes_text(&record.record),
            collection: record.collection.name(),
            paused: record.paused,
            divergent: record.divergent,
            version: record.version.map(|version| VersionView {
                generation: version.generation.into(),
                version: version.version.into(),
            }),
            may_hold_credit: record.may_hold_credit,
            writes_waiting: record.writes_waiting,
        }
    }
}

/// The version of a record's write (Dispatch wire 6.2).
#[derive(Serialize)]
pub struct VersionView {
    /// The generation of the write.
    pub generation: WholeNumber,
    /// Its position in that generation.
    pub version: WholeNumber,
}
