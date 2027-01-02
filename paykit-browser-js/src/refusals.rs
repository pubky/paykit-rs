//! The refusals a page was shown and may confirm.
//!
//! The SDK takes a confirmation as the exact [`Refusal`] the user saw, with all its evidence, and a
//! page can't hold one. So [`Refusals`] keeps it, and the page gets a random 128-bit reference to
//! pass back. Nothing stands for a refusal but that reference, and every one that names none is
//! refused: one never given, one whose refusal was dropped, and one from before the page was
//! loaded, which can't name another refusal by chance as a counter could.

use std::collections::VecDeque;

use paykit_sdk::Refusal;
use pubky_dispatch_core::enc;

use crate::error::WalletError;
use crate::input::{bytes_text, fixed_bytes};

/// The most refusals kept at a time. The one shown longest ago is dropped for a new one.
pub const MAX_REFUSALS: usize = 256;

/// The refusals of one open wallet, for as long as it is open.
#[derive(Default)]
pub struct Refusals {
    /// Each under its reference, the one shown last at the end. No two are equal.
    kept: VecDeque<([u8; 16], Refusal)>,
}

impl Refusals {
    /// The exact refusal the reference `text` was given for.
    ///
    /// # Errors
    ///
    /// [`WalletError::InvalidInput`] naming `field`, for a text that names no refusal kept here.
    pub fn get(&self, text: &str, field: &'static str) -> Result<&Refusal, WalletError> {
        let reference = fixed_bytes::<16>(text, field)?;
        self.kept
            .iter()
            .find(|(kept, _)| *kept == reference)
            .map(|(_, refusal)| refusal)
            .ok_or(WalletError::InvalidInput { field })
    }

    /// Keep `refusal`, and give its reference: the same one for an equal refusal kept already.
    /// `None`, with nothing kept, when there is no secure randomness for a reference. The user then
    /// can't confirm this showing of the refusal.
    ///
    /// Only for a refusal a user may confirm
    /// ([`RefusalView`](crate::views::refusal::RefusalView)).
    pub(crate) fn keep(&mut self, refusal: &Refusal) -> Option<String> {
        let known = self.kept.iter().position(|(_, kept)| kept == refusal);
        let entry = match known.and_then(|at| self.kept.remove(at)) {
            Some(entry) => entry,
            None => (enc::random_bytes().ok()?, refusal.clone()),
        };
        let text = bytes_text(&entry.0);
        if self.kept.len() == MAX_REFUSALS {
            self.kept.pop_front();
        }
        self.kept.push_back(entry);
        Some(text)
    }
}

/// Only how many: a refusal names people and amounts, and its reference confirms it.
impl std::fmt::Debug for Refusals {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Refusals")
            .field("kept", &self.kept.len())
            .finish()
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;
