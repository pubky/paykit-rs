//! The bytes of Paykit's backup layer (Dispatch spec 12.4): the app's local state, compressed,
//! as signed messages repeat names, certificates and identifiers a lot.
//!
//! **Only Paykit's layer is compressed.** How far text compresses depends on everything
//! beside it, and a contact chooses some of the text here. So whoever stores the backups and
//! works with such a contact could learn from their sizes something about what else this
//! layer holds, such as what the wallet keeps for other contacts. The app's secret keys are
//! never among it: they are the client's, outside this layer, and nothing added to Paykit's
//! local state may hold any. Certificates, with their public keys, are.
//!
//! Two kinds of rows stay out of it: the requests that other apps of the identity
//! sent under a label ([`crate::deletions::others_requests`]), and what a restore makes anew ([`leave_out`]).
//!
//! A restore reads the layer from bytes the host kept, so they are untrusted here: a layer
//! unpacks to at most what a restore can commit, and unpacking stops there.

use std::collections::BTreeSet;

use miniz_oxide::deflate::compress_to_vec_zlib;
use miniz_oxide::inflate::{decompress_to_vec_zlib_with_limit, TINFLStatus};
use pubky_dispatch_client::error::StoreError;
use pubky_dispatch_client::store::{KeyValue, MAX_BATCH_BYTES};

use crate::deletions::lookup;
use crate::short_list::ShortList;
use crate::state::StateKey;

/// zlib's usual level: a third less speed than the fastest gives about a fifth less size.
const LEVEL: u8 = 6;

/// Why a layer doesn't unpack.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Unreadable {
    /// It holds more than a restore's one commit takes, whatever is in it.
    TooLarge,
    /// These aren't bytes [`pack`] wrote.
    Corrupt,
}

impl Unreadable {
    /// The refusal of the store a layer too large would meet if it were installed.
    pub(crate) fn store_failure(&self) -> Option<StoreError> {
        match self {
            Self::TooLarge => Some(StoreError::TooLarge {
                size: MAX_BATCH_BYTES.saturating_add(1),
                cap: MAX_BATCH_BYTES,
            }),
            Self::Corrupt => None,
        }
    }
}

impl std::fmt::Display for Unreadable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::TooLarge => "Paykit's layer holds more than a restore can commit",
            Self::Corrupt => "Paykit's layer doesn't read as local state",
        })
    }
}

/// The families of rows that a restore makes anew or does without, whatever a backup says, as a
/// pattern. This is their one list: a backup is written without them ([`leave_out`]), and the
/// restore passes over them (`crate::protocol::restore_paykit_layer`). The restore's match names
/// every family and has no arm that can't be reached, so it takes none of these.
macro_rules! made_anew {
    () => {
        // What a restore sets itself, or what is true of one installation only: whether the shared
        // records are listed and under which certificate, the passes owed after a restore, that
        // the app was removed, how it last tried to raise the block floor, and up to which
        // provider loss it looked at the claims seen settled.
        StateKey::RecordsUnlisted
            | StateKey::MissedUnlisted
            | StateKey::ListedCert
            | StateKey::PayerPassOwed
            | StateKey::OwnResendOwed
            | StateKey::ListDiscovery
            | StateKey::AppRemoved
            | StateKey::RaiseRetry
            | StateKey::SettledSinceLoss
            // The lists are read again before any payment, as the backup's copy of the deny list
            // may be stale by any time (Paykit spec 8.1), and a deny change is told again then.
            | StateKey::ListsRead
            | StateKey::ListsReadUnder
            | StateKey::ListsTold
            | StateKey::Flagged
            | StateKey::FlaggedBehind
            // The first read writes the service time again. Until then the device clock judges.
            | StateKey::ServiceTime
            // The client tells again of the entries and the events it restores: a stored entry's
            // note is kept anew then (`stored.rs`), and taking an event again changes nothing, as
            // a dropped entry's time is in its sender's mark already (`marks.rs`).
            | StateKey::StoredNote { .. }
            | StateKey::Taken(_)
            // The client leaves its kept batches out of a restore.
            | StateKey::HeldWrite { .. }
            | StateKey::CancellationBatch(_)
            | StateKey::OpeningBatch { .. }
            // Only the original installation sends this end. A restore settles its shared end
            // through the outgoing delivery notices.
            | StateKey::OwedEnd(_)
            // Written with each journal entry restored, as open, so the first resume reads them
            // all (`state::JournalRow`).
            | StateKey::JournalRow { .. }
            // What finds the kept receipts is built from them (`deletions/lookup.rs`), except the
            // rows of a settlement (`rcs/`) and the list of shared ones, which `leave_out` tells
            // of. The listing notes the records that don't read.
            | StateKey::ReceiptsOfRecord(_)
            | StateKey::ShortList(_)
            | StateKey::ShortListed(ShortList::UnnamedReceipts | ShortList::UnreadRecords, _)
            // The index of the limit on requests not yet accepted is the records': the listing,
            // which comes before any request is judged, observes each again (`open_requests.rs`).
            | StateKey::OpenRequest { .. }
            | StateKey::PaidSender(_)
            | StateKey::AllowerOf(_)
            | StateKey::PeriodRecorded { .. }
    };
}
pub(crate) use made_anew;

/// Leave out of `state`, the rows of a backup, what a restore makes anew: the rows of
/// [`made_anew`], and of what finds the receipts of a settlement (`rcs/`) all that the receipts
/// themselves say. The rows of a receipt another settlement finds stay, with the list of such
/// receipts ([`ShortList::SharedReceipts`]): the record that named that settlement may have moved,
/// and nothing else in the backup names it then.
///
/// Any other row stays, one of a family the SDK doesn't know included.
pub(crate) fn leave_out(state: &mut Vec<KeyValue>) {
    let shared: BTreeSet<_> = state
        .iter()
        .filter_map(|(key, _)| match StateKey::parse(key)? {
            StateKey::ShortListed(ShortList::SharedReceipts, receipt) => Some(receipt),
            _ => None,
        })
        .collect();
    state.retain(|(key, value)| match StateKey::parse(key) {
        Some(made_anew!()) => false,
        Some(StateKey::ReceiptsOfSettlement(_)) => {
            !shared.is_empty() && lookup::finds_any(value, &shared)
        }
        _ => true,
    });
}

/// The layer of `state`, encoded as the client encodes local state.
pub(crate) fn pack(state: &[u8]) -> Vec<u8> {
    compress_to_vec_zlib(state, LEVEL)
}

/// What [`pack`] was given. The restore commits every key and value in it under its longer
/// key in the store, so a state over [`MAX_BATCH_BYTES`] never fits the commit.
pub(crate) fn unpack(layer: &[u8]) -> Result<Vec<u8>, Unreadable> {
    unpack_within(
        layer,
        usize::try_from(MAX_BATCH_BYTES).unwrap_or(usize::MAX),
    )
}

fn unpack_within(layer: &[u8], limit: usize) -> Result<Vec<u8>, Unreadable> {
    decompress_to_vec_zlib_with_limit(layer, limit).map_err(|error| match error.status {
        TINFLStatus::HasMoreOutput => Unreadable::TooLarge,
        _ => Unreadable::Corrupt,
    })
}

#[cfg(test)]
mod tests {
    use pubky_dispatch_core::enc::b64;

    use super::*;
    use crate::state::{self, key};

    /// Bytes that don't repeat, so they don't compress.
    fn noise(len: usize) -> Vec<u8> {
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        std::iter::repeat_with(|| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state.to_le_bytes()[0]
        })
        .take(len)
        .collect()
    }

    #[test]
    fn test_backup_layer_leaves_out_only_what_a_restore_makes_anew() {
        let (shared, plain) = ([7; 32], [8; 32]);
        let row = |of: &[u8], receipts: &[[u8; 32]]| {
            let (of, receipts) = (b64(of), b64(&receipts.concat()));
            let d = serde_json::json!({ "of": of, "receipts": receipts });
            state::encode(&d).unwrap()
        };
        let of_settlement =
            |id: &[u8], receipts: &[[u8; 32]]| (key::receipts_of_settlement(id), row(id, receipts));
        let mark = || state::encode(&true).unwrap();
        let listed = ShortList::SharedReceipts.entry(&shared);
        let made_anew = [
            (ShortList::SharedReceipts.name().into(), b"1".to_vec()),
            (ShortList::UnnamedReceipts.entry(&plain), mark()),
            (ShortList::UnreadRecords.entry(&plain), mark()),
            (key::receipts_of_record(&shared), row(&shared, &[shared])),
            of_settlement(b"one", &[plain]),
            // One that doesn't read finds nothing, so a restore builds it from the receipts.
            (key::receipts_of_settlement(b"two"), b"damaged".to_vec()),
            (key::RECORDS_UNLISTED.into(), mark()),
        ];
        let stays = [
            (key::HOLD_EPOCH.into(), b"read".to_vec()),
            (key::retained_receipt(&shared), b"read".to_vec()),
            (listed, mark()),
            of_settlement(b"three", &[plain, shared]),
            // No family the SDK knows: a new one, and a key that isn't as it writes it.
            ("zz/new".into(), mark()),
            (format!("{}/", key::RECORDS_UNLISTED), mark()),
            (key::receipts_of_record(&shared) + "=", mark()),
        ];
        let rows = |of: &[(String, Vec<u8>)]| -> Vec<KeyValue> {
            let row = |(key, value): &(String, Vec<u8>)| (key.clone().into(), value.clone());
            of.iter().map(row).collect()
        };
        let mut state = rows(&made_anew);
        state.extend(rows(&stays));
        state.push((vec![0xff], Vec::new()));
        leave_out(&mut state);
        let mut expected = rows(&stays);
        expected.push((vec![0xff], Vec::new()));
        assert_eq!(state, expected);
    }

    #[test]
    fn test_backup_layer_unpacks_what_was_packed() {
        for state in [Vec::new(), vec![7; 100_000], noise(100_000)] {
            assert_eq!(unpack(&pack(&state)), Ok(state));
        }
    }

    #[test]
    fn test_backup_layer_stops_unpacking_at_its_limit() {
        for state in [vec![0; 10_000], noise(10_000)] {
            let layer = pack(&state);
            assert_eq!(unpack_within(&layer, 10_001), Ok(state));
            assert_eq!(unpack_within(&layer, 9_999), Err(Unreadable::TooLarge));
        }
    }

    #[test]
    fn test_backup_layer_over_a_restores_commit_is_refused_as_too_large() {
        // A few hundred bytes per megabyte: a small backup that unpacks to more than any
        // restore commits.
        let limit = usize::try_from(MAX_BATCH_BYTES).unwrap();
        let layer = pack(&vec![0; limit + 1]);
        assert!(layer.len() < 100_000, "{}", layer.len());
        let refused = unpack(&layer).unwrap_err();
        assert_eq!(refused, Unreadable::TooLarge);
        assert!(matches!(
            refused.store_failure(),
            Some(StoreError::TooLarge { size, cap }) if size > cap && cap == MAX_BATCH_BYTES
        ));
    }

    #[test]
    fn test_backup_layer_damaged_is_refused() {
        let layer = pack(b"rows of the local state, rows of the local state");
        assert_eq!(unpack(&[]), Err(Unreadable::Corrupt));
        assert_eq!(unpack(&layer[..layer.len() - 1]), Err(Unreadable::Corrupt));
        // The checksum covers what is inside.
        for at in [layer.len() / 2, layer.len() - 1] {
            let mut changed = layer.clone();
            changed[at] ^= 1;
            assert_eq!(unpack(&changed), Err(Unreadable::Corrupt), "byte {at}");
        }
        assert_eq!(Unreadable::Corrupt.store_failure(), None);
    }
}
