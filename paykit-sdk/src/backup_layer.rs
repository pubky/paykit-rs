//! The bytes of Paykit's backup layer (Dispatch spec 12.4): the app's whole local state,
//! compressed, as signed messages repeat names, certificates and identifiers a lot.
//!
//! **Only Paykit's layer is compressed.** How far text compresses depends on everything
//! beside it, and a contact chooses some of the text here. So whoever stores the backups and
//! works with such a contact could learn from their sizes something about what else this
//! layer holds, such as what the wallet keeps for other contacts. The app's keys are never
//! among it: they are the client's, outside this layer, and nothing added to Paykit's local
//! state may hold any.
//!
//! A restore reads the layer from bytes the host kept, so they are untrusted here: a layer
//! unpacks to at most what a restore can commit, and unpacking stops there.

use miniz_oxide::deflate::compress_to_vec_zlib;
use miniz_oxide::inflate::{decompress_to_vec_zlib_with_limit, TINFLStatus};
use pubky_dispatch_client::error::StoreError;
use pubky_dispatch_client::store::MAX_BATCH_BYTES;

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
    use super::*;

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
