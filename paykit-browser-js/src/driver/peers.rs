//! Calls for several contacts at once ([`Driver::keep_peers`], [`Driver::remove_peers`]).

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;

use paykit_sdk::{Paykit, PaykitError, PeerAnswer, PeersCall};

use super::{if_approved, Command, Driver, Shared};
use crate::error::WalletError;
use crate::input::pubky_id;

/// What a call for several contacts came to for one of them.
#[derive(Clone, Debug)]
pub struct PeerOutcome {
    /// The contact, as the call named it.
    pub peer: String,
    /// `None` once it is done for this contact, else why it isn't known to be, as the call for it
    /// alone would fail.
    ///
    /// `OutcomeUnknown`, `Storage` and `Recovery` can mean that it was applied: its answer is
    /// missing, or the wallet stopped before it could tell. With any other error it wasn't.
    pub error: Option<WalletError>,
}

impl Driver<Paykit> {
    /// Add each of `peers`, named by their Pubky IDs, as a contact ([`PeersCall::keep`]). Each has
    /// an outcome of its own, in the order given, also one that is no Pubky ID
    /// ([`WalletError::InvalidInput`]).
    ///
    /// The call takes as many turns as the contacts need, and the other calls go between two of
    /// them. When a later turn fails, as when the wallet closes, each contact without an outcome by
    /// then has that error. An addition the Dispatch didn't answer is an error too: it may have
    /// been applied, and otherwise goes again by itself. [`PeerOutcome::error`] says which errors
    /// leave open whether it was applied.
    ///
    /// # Errors
    ///
    /// As [`Self::call`], and the error of a turn that fails before any contact has an outcome.
    /// Nothing was written then.
    pub fn keep_peers(
        &self,
        peers: Vec<String>,
    ) -> impl Future<Output = Result<Vec<PeerOutcome>, WalletError>> + Send {
        for_peers(&self.shared, peers, PeersCall::keep)
    }

    /// Remove each of `peers` for the user ([`PeersCall::remove`]): as a contact, and the grant to
    /// reply. One that isn't there is removed as well, and one that is blocked stays blocked. The
    /// outcomes are as for [`Self::keep_peers`].
    ///
    /// # Errors
    ///
    /// As [`Self::keep_peers`].
    pub fn remove_peers(
        &self,
        peers: Vec<String>,
    ) -> impl Future<Output = Result<Vec<PeerOutcome>, WalletError>> + Send {
        for_peers(&self.shared, peers, PeersCall::remove)
    }
}

impl Shared<Paykit> {
    /// One turn of `call` ([`Paykit::peers_turn`]), which comes back with the answers.
    fn peers_turn(
        &self,
        mut call: PeersCall,
    ) -> impl Future<Output = Result<(Vec<PeerAnswer>, PeersCall), WalletError>> + Send {
        self.queue(
            |wallet| {
                Box::pin(if_approved(wallet, |wallet| {
                    Box::pin(async move {
                        let answers = wallet.peers_turn(&mut call).await?;
                        Ok((answers, call))
                    })
                }))
            },
            Command::Call,
        )
    }
}

/// Make the turns of the call that `call` returns for `peers`, the first queued before this
/// returns.
fn for_peers(
    shared: &Arc<Shared<Paykit>>,
    peers: Vec<String>,
    call: fn(&[[u8; 32]]) -> PeersCall,
) -> impl Future<Output = Result<Vec<PeerOutcome>, WalletError>> + Send {
    let named = peers.into_iter().map(|peer| {
        let id = pubky_id(&peer, "peers");
        (peer, id)
    });
    let named: Vec<_> = named.collect();
    let ids = named.iter().filter_map(|(_, id)| id.as_ref().ok());
    let ids: Vec<_> = ids.copied().collect();
    let shared = Arc::clone(shared);
    let mut turn = shared.peers_turn(call(&ids));
    async move {
        let mut done = BTreeMap::new();
        let stopped = loop {
            // A turn that fails wrote nothing.
            match turn.await.map_err(WalletError::before_the_call_wrote) {
                Ok((answers, call)) => {
                    let errors = answers
                        .into_iter()
                        .map(|answer| (answer.peer, answer.answer.err().map(why_not)));
                    done.extend(errors);
                    if call.is_done() {
                        break None;
                    }
                    turn = shared.peers_turn(call);
                }
                Err(error) if done.is_empty() => return Err(error),
                Err(error) => break Some(error),
            }
        };
        let outcome = |(peer, id)| PeerOutcome {
            peer,
            error: match id {
                Ok(id) => done.get(&id).unwrap_or(&stopped).clone(),
                Err(error) => Some(error),
            },
        };
        Ok(named.into_iter().map(outcome).collect())
    }
}

/// The error of a contact's answer. A request without an answer is kept, so an unknown outcome
/// that names no kept batch wrote nothing of the contact. A failure of the store and an alarm stay
/// as they are.
fn why_not(error: PaykitError) -> WalletError {
    WalletError::from(error).before_the_call_wrote()
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use pubky_dispatch_client::app::{Alarm, AppError};
    use pubky_dispatch_client::error::{StoreError, TransportError};

    use super::*;

    #[test]
    fn test_driver_contact_is_in_doubt_only_if_its_request_is_kept() {
        let timeout = || AppError::Transport(TransportError::Timeout);
        assert_eq!(why_not(timeout().into()).case(), "NotSent");
        let kept = AppError::Kept {
            batch_id: [9; 16],
            error: Box::new(timeout()),
        };
        assert_eq!(why_not(kept.into()).case(), "OutcomeUnknown");
    }

    #[test]
    fn test_driver_contact_after_a_store_failure_or_an_alarm_keeps_that_case() {
        let alarm = AppError::Alarm(Alarm::Equivocation { version: 1 });
        let kept = AppError::Kept {
            batch_id: [9; 16],
            error: Box::new(alarm.clone()),
        };
        let store = AppError::Store(StoreError::Corrupt);
        for (error, case) in [(alarm, "Recovery"), (kept, "Recovery"), (store, "Storage")] {
            assert_eq!(why_not(error.into()).case(), case);
        }
    }
}
