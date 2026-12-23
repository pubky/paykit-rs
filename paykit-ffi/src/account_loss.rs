//! Starting the identity's account again after its Dispatch lost the account's data
//! (Dispatch spec 12.6, 12.8; Paykit spec 7.3).

use crate::{
    fixed,
    self_enroll::{
        clear_records_replaced, keyring_of, map_restore_error, map_signer_error, own_secret,
        paykit_protocols,
    },
    LocalSigner, NativeWallet, SignerStore, WalletError, WalletHost,
};
use pubky_dispatch_client::error::ClientError;
use pubky_dispatch_client::transport::TransportError;
use pubky_dispatch_core::records::is_origin;
use pubky_dispatch_signer::{
    Alert, AppFate, IdentitySecret, KeyRecoveryConfirmed, KeyRecoveryKind, KeyRecoveryStop,
    KeyRecoverySurvey, RecordsFault, Refusal, Signer, SignerEnv, SignerError, SignerStatus,
    UserAction,
};
use std::sync::Arc;

/// Why an identity's account has to start again ([`AccountLoss`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum AccountLossReason {
    /// The Dispatch lost the account's data, and its operator can't bring it back.
    DataLost,
    /// What the Dispatch or the Homeserver shows contradicts what they showed before, as after
    /// the Dispatch went back to older data. The wallet stopped, and no wait ends that.
    DataContradicts,
}

/// An account that has to start again: its Dispatch lost the account's data, or shows data the
/// wallet can't go on from (Dispatch spec 12.6). `NativeWallet::account_loss` answers it and
/// `WalletHost::start_account_again` takes it, unchanged.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct AccountLoss {
    /// The origin of the Dispatch the account is at, where it starts again.
    pub dispatch_origin: String,
    /// The generation that is lost. The account starts again at a later one, so a start already
    /// made for this loss is told from one still needed.
    pub generation: u64,
    /// Why the account has to start again.
    pub reason: AccountLossReason,
}

#[uniffi::export]
impl WalletHost {
    /// Start the identity's account again after its Dispatch lost the account's data, on the
    /// user's tap (Dispatch spec 12.6, 12.8; Paykit spec 7.3). It works from whatever this
    /// device holds: the signer's records, older ones, a restore that wasn't finished, records
    /// that no longer read, or none, as on a new phone; and where the identity's
    /// `identity.json` or the signer's backup is missing or doesn't read.
    ///
    /// Call it only when the user taps it, and offer that only while
    /// `NativeWallet::account_loss` answers a loss, which is `loss`. The tap is the user's
    /// confirmation: the host asks nothing more. `signer_id` is the ID the wallet saved last,
    /// as for `WalletHost::restore_own_signer`.
    ///
    /// When another installation signs, such as Pubky Ring, this changes nothing and returns
    /// `WalletError::NotSigner`: the host points the user to that app, which starts the account
    /// again. Where no copy of `identity.json` is left anywhere, nothing names a signer, and this
    /// goes on: a missing copy never locks out whoever holds the identity key. No app is known
    /// then, so each one has to connect again, this wallet included, and the answer names none.
    ///
    /// After a failure, call this again with the same `signer_id` and `loss`: it finishes a start
    /// that had begun, and begins no second one. It begins another only where the first can't end:
    /// the Dispatch refused it for good, no longer answers it under the key it was made for, or
    /// lost the account again. Called again after it returned, it changes nothing. `WalletError::RetryLater` means that the Dispatch or the
    /// Homeserver gave no usable answer for now, as in an outage.
    /// `WalletError::UpdateRequired` means that a newer version of the signer wrote this device's
    /// records or the signer's backup: nothing changes, and the updated app goes on.
    ///
    /// Save the returned signer ID as after a restore. Then the wallet calls
    /// `NativeWallet::receive` and `NativeWallet::finish_reconciliation`, as after every provider
    /// loss. Money, contacts and history stay. A payment from before the loss is made again only
    /// by hand, after the user saw that it may already be paid. Nothing pays by itself until the
    /// user sets up a new Allowance.
    ///
    /// The call goes on when the host stops waiting for it. The host's `WalletHomeserver`
    /// session and the identity secret are as for `WalletHost::restore_own_signer`.
    pub async fn start_account_again(
        &self,
        identity_secret: Vec<u8>,
        signer_id: Vec<u8>,
        loss: AccountLoss,
    ) -> Result<LocalSigner, WalletError> {
        let secret = own_secret(identity_secret)?;
        let saved = fixed(signer_id, "signer id")?;
        if !is_origin(&loss.dispatch_origin) {
            return Err(WalletError::invalid("dispatch origin"));
        }
        let this = self.clone();
        crate::runtime::run(move || async move {
            let _turn = this.signer_turn().await?;
            let store = SignerStore::new(this.store.clone());
            let identity = keyring_of(&secret)?.public_key();
            let start = StartAgain {
                env: this.signer_env(identity, &store, paykit_protocols()?),
                store: store.clone(),
                secret,
                saved,
                loss,
            };
            let answer = Box::pin(start.run()).await;
            let released = store.finish_leases().await;
            if answer.is_err() {
                released?;
            }
            answer
        })
        .await
    }
}

#[uniffi::export]
impl NativeWallet {
    /// Whether the identity's account has to start again, and what
    /// `WalletHost::start_account_again` takes for it (Dispatch spec 12.6). It sends no request:
    /// it answers what the last `NativeWallet::receive` found, also after
    /// `WalletHost::load`, so a host asks after each `receive`.
    ///
    /// The host offers the start, in a pop-up and in its settings, only while this answers a
    /// loss. An outage is never one, however long it lasts, nor is a recovery notice the
    /// Dispatch hasn't called permanent: its operator may still bring the data back. A wallet
    /// that another copy took over from ([`NativeWallet::paused`]) answers none, since that copy
    /// is the one to ask. After the account started again, the next `receive` that follows it
    /// ends the loss.
    pub async fn account_loss(&self) -> Result<Option<AccountLoss>, WalletError> {
        self.with_wallet(move |wallet| {
            Box::pin(async move {
                // Local inspection reloads a failed commit without handing duties to the host.
                wallet.app_mut().pending_duty_events().await?;
                if wallet.paused().is_some() {
                    return Ok(None);
                }
                let app = wallet.app();
                let reason = if app.recovery_required().is_some_and(|told| told.permanent) {
                    AccountLossReason::DataLost
                } else if app.alarm().is_some() {
                    // Only a later generation ends an alarm.
                    AccountLossReason::DataContradicts
                } else {
                    return Ok(None);
                };
                let own = app.own_identity();
                Ok(Some(AccountLoss {
                    dispatch_origin: own.inbox().url.clone(),
                    generation: own.generation(),
                    reason,
                }))
            })
        })
        .await
    }
}

/// One call of [`WalletHost::start_account_again`].
struct StartAgain {
    env: SignerEnv,
    store: Arc<SignerStore>,
    secret: IdentitySecret,
    saved: [u8; 16],
    loss: AccountLoss,
}

/// What [`StartAgain::found`] saw of a start for the loss.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Found {
    /// None has begun.
    Nothing,
    /// None has begun, and this device's signer records don't read, so the start replaces them.
    Unreadable,
    /// One has begun: these records hold it, or a copy at a later generation shows it.
    Begun,
}

impl StartAgain {
    async fn run(&self) -> Result<LocalSigner, WalletError> {
        // It reads only, from whatever the store holds, and asks the Dispatch first: in an
        // outage nothing changes, and past it the Dispatch is known to answer.
        let survey = Signer::survey_provider_loss_with_key(
            self.env.clone(),
            keyring_of(&self.secret)?,
            &self.loss.dispatch_origin,
        );
        let survey = Box::pin(survey).await.map_err(map_restore_error)?;
        self.store.finish_leases().await?;
        let found = self.found(&survey).await?;
        if found == Found::Begun {
            if let Some(done) = self.finish(&survey).await? {
                return Ok(done);
            }
            self.store.finish_leases().await?;
        }
        // The user's tap is the confirmation.
        let confirmed = KeyRecoveryConfirmed::shown_and_confirmed(&survey, &[]);
        let declared = Signer::declare_provider_loss_with_key(
            self.env.clone(),
            keyring_of(&self.secret)?,
            confirmed,
        );
        let signer = Box::pin(declared).await.map_err(map_restore_error)?;
        let replaced = found == Found::Unreadable;
        self.answer(signer, &survey, Vec::new(), replaced).await
    }

    /// What this device and the newest copy show of a start for this loss. Refuses when that
    /// copy names another installation than the one whose ID the wallet saved and the one these
    /// records are of.
    async fn found(&self, survey: &KeyRecoverySurvey) -> Result<Found, WalletError> {
        let opened = Signer::open(self.env.clone(), keyring_of(&self.secret)?).await;
        let mut unreadable = false;
        let mut here = match opened {
            Ok(signer) => Some(signer),
            Err(SignerError::Refused(Refusal::NotSetUp)) => None,
            Err(
                SignerError::StoredData(_)
                | SignerError::Records(
                    RecordsFault::Undecodable { .. }
                    | RecordsFault::OtherIdentity
                    | RecordsFault::Incomplete
                    | RecordsFault::Damaged(_),
                ),
            ) => {
                unreadable = true;
                None
            }
            Err(error) => return Err(map_signer_error(error)),
        };
        let own = |id| id == self.saved || here.as_ref().is_some_and(|s| s.install_id() == id);
        // With no copy anywhere, nothing names a signer.
        let copy = survey.kind != KeyRecoveryKind::ProviderLoss { lost: None };
        let another_signs = copy && !own(survey.signer);
        let later = survey.generation > self.loss.generation;
        let pending = here.as_ref().is_some_and(recovering);
        let told = match &mut here {
            // Delivered, and held back from the Homeserver by an alarm of the lost generation.
            Some(signer) if later && !pending && !another_signs => clear_alarms(signer).await,
            _ => Ok(()),
        };
        if let Some(signer) = here {
            let _ = signer.close().await;
        }
        self.store.finish_leases().await?;
        if another_signs {
            return Err(WalletError::NotSigner);
        }
        told.map_err(map_restore_error)?;
        Ok(if later || pending {
            Found::Begun
        } else if unreadable {
            Found::Unreadable
        } else {
            Found::Nothing
        })
    }

    /// Finish the start that has begun. `None` when it can't be finished, so another one is
    /// needed: the Dispatch, which just answered the survey, refused it for good, answers under
    /// another key than the one it was made for, or no longer holds the account.
    async fn finish(&self, survey: &KeyRecoverySurvey) -> Result<Option<LocalSigner>, WalletError> {
        let finished = Signer::restore_own(
            self.env.clone(),
            keyring_of(&self.secret)?,
            self.saved,
            UserAction::started(),
        );
        let mut finished = match Box::pin(finished).await {
            Ok(finished) => finished,
            Err(error) => return unfinished(error),
        };
        // The restore returns the signer also when the delivery failed. The same step made once
        // more says why.
        if let SignerStatus::Recovering { .. } = finished.signer.status() {
            if let Err(error) = finished.signer.resume().await {
                let _ = finished.signer.close().await;
                return unfinished(error);
            }
        }
        let generation = finished
            .signer
            .identity_doc()
            .map_err(map_signer_error)?
            .map_or(0, |doc| doc.generation());
        if recovering(&finished.signer) || generation <= self.loss.generation {
            let _ = finished.signer.close().await;
            return Ok(None);
        }
        let (cut_off, replaced) = (finished.cut_off, finished.records_replaced);
        let answer = self.answer(finished.signer, survey, cut_off, replaced);
        answer.await.map(Some)
    }

    /// The answer, once the new generation is on the Homeserver too: an alarm of the lost one
    /// would hold it back there, and a provider loss is the way out of an alarm (Dispatch spec
    /// 12.6).
    async fn answer(
        &self,
        mut signer: Signer,
        survey: &KeyRecoverySurvey,
        mut cut_off: Vec<[u8; 16]>,
        records_replaced: bool,
    ) -> Result<LocalSigner, WalletError> {
        let answer = async {
            clear_alarms(&mut signer).await?;
            // Also of a restore these records hold that never told it.
            let records_replaced =
                records_replaced || signer.alerts().contains(&Alert::RecordsReplaced);
            clear_records_replaced(&mut signer).await?;
            cut_off.extend(survey.apps.iter().filter_map(|(app, fate)| {
                matches!(fate, AppFate::CertificateNotFound).then_some(*app)
            }));
            let newest = signer.identity_doc()?;
            cut_off.retain(|app| {
                newest
                    .as_ref()
                    .is_none_or(|doc| doc.listed_cert(app).is_none())
            });
            cut_off.sort_unstable();
            cut_off.dedup();
            Ok(LocalSigner {
                signer_id: signer.install_id().into(),
                cut_off: cut_off.into_iter().map(Vec::from).collect(),
                records_replaced,
            })
        }
        .await;
        // The account started again whether or not its records close in time.
        let _ = signer.close().await;
        answer.map_err(map_restore_error)
    }
}

/// Whether `signer` holds a start its Dispatch hasn't taken.
fn recovering(signer: &Signer) -> bool {
    matches!(
        signer.status(),
        SignerStatus::Recovering { .. } | SignerStatus::RecoveryRefused { .. }
    )
}

/// Clear the alarms `signer` holds, and publish what they held back.
async fn clear_alarms(signer: &mut Signer) -> Result<(), SignerError> {
    let mut held = false;
    for told in signer.alert_occurrences() {
        if matches!(
            told.alert,
            Alert::Rollback { .. } | Alert::Equivocation { .. }
        ) {
            signer.clear_alert(&told).await?;
            held = true;
        }
    }
    if held {
        signer.resume().await?;
    }
    Ok(())
}

/// What a start that wasn't finished answers: `None` where trying again wouldn't finish it.
fn unfinished(error: SignerError) -> Result<Option<LocalSigner>, WalletError> {
    match error {
        SignerError::Dispatch(
            ClientError::BadServiceSignature { .. }
            | ClientError::Transport(TransportError::UnreadableSignedHeader { .. }),
        )
        | SignerError::Refused(Refusal::KeyRecovery(
            KeyRecoveryStop::NotServing | KeyRecoveryStop::DispatchCopy,
        )) => Ok(None),
        error => match map_restore_error(error) {
            WalletError::Recovery { .. } | WalletError::Permanent { .. } => Ok(None),
            error => Err(error),
        },
    }
}
