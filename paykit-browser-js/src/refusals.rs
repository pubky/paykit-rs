//! The refusals a page was shown and may confirm.
//!
//! The SDK takes a confirmation as the exact [`Refusal`] the user saw, with all its evidence, and a
//! page can't hold one. So [`Refusals`] keeps it, and the page gets a random 128-bit reference to
//! pass back. Nothing stands for a refusal but that reference, and every one that names none is
//! refused: one never given, one whose refusal was dropped, and one from before the page was
//! loaded, which can't name another refusal by chance as a counter could.
//!
//! The latest list of requests has its refusals kept apart: a long one never pushes out
//! the reference the user is about to pay with, nor its own first ones.

use std::collections::VecDeque;

use paykit_sdk::Refusal;
use pubky_dispatch_core::enc;

use crate::error::WalletError;
use crate::input::{bytes_text, fixed_bytes};

/// The most refusals kept at a time, without those of the latest list. The one shown longest ago is
/// dropped for a new one.
pub const MAX_REFUSALS: usize = 256;

/// A refusal under its reference.
type Kept = ([u8; 16], Refusal);

/// The refusals of one open wallet, for as long as it is open.
#[derive(Default)]
pub struct Refusals {
    /// The one shown last at the end. No two are equal.
    kept: VecDeque<Kept>,
    /// Those of the latest list. One that is in `kept` too has the same reference there.
    listed: Vec<Kept>,
}

impl Refusals {
    /// The exact refusal the reference `text` was given for.
    ///
    /// # Errors
    ///
    /// [`WalletError::InvalidInput`] naming `field`, for a text that names no refusal kept here.
    pub fn get(&self, text: &str, field: &'static str) -> Result<&Refusal, WalletError> {
        let reference = fixed_bytes::<16>(text, field)?;
        let mut all = self.kept.iter().chain(&self.listed);
        all.find(|(kept, _)| *kept == reference)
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
        let reference = self.reference_of(refusal, &[])?;
        self.kept.retain(|(kept, _)| *kept != reference);
        if self.kept.len() == MAX_REFUSALS {
            self.kept.pop_front();
        }
        self.kept.push_back((reference, refusal.clone()));
        Some(bytes_text(&reference))
    }

    /// Show a list with `show`, which gets what keeps a refusal as [`Self::keep`] does, but for the
    /// list: each stays until the next list replaces it, however many there are, and none counts
    /// toward [`MAX_REFUSALS`].
    pub(crate) fn list<T>(
        &mut self,
        show: impl FnOnce(&mut dyn FnMut(&Refusal) -> Option<String>) -> T,
    ) -> T {
        let mut listed = Vec::new();
        let shown = show(&mut |refusal| {
            let reference = self.reference_of(refusal, &listed)?;
            listed.push((reference, refusal.clone()));
            Some(bytes_text(&reference))
        });
        self.listed = listed;
        shown
    }

    /// The reference of an equal refusal kept here or in `listed`, or else a new one. `None` when
    /// there is no secure randomness for it.
    fn reference_of(&self, refusal: &Refusal, listed: &[Kept]) -> Option<[u8; 16]> {
        let mut all = self.kept.iter().chain(&self.listed).chain(listed);
        match all.find(|(_, kept)| kept == refusal) {
            Some((reference, _)) => Some(*reference),
            None => enc::random_bytes().ok(),
        }
    }
}

/// Only how many: a refusal names people and amounts, and its reference confirms it.
impl std::fmt::Debug for Refusals {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Refusals")
            .field("kept", &self.kept.len())
            .field("listed", &self.listed.len())
            .finish()
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;
