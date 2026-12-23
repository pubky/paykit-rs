//! Starting the identity's account again after its Dispatch lost the account's data
//! (Dispatch spec 12.6, 12.8; Paykit spec 7.3).

use crate::{
    fixed,
    self_enroll::{
        clear_records_replaced, keyring_of, map_restore_error, map_signer_error, own_secret,
        paykit_protocols, stored_origin,
    },
    LocalSigner, NativeWallet, SignerStore, WalletError, WalletHost,
};
use pubky_dispatch_client::client::{Credentials, DispatchClient};
use pubky_dispatch_client::error::ClientError;
use pubky_dispatch_client::transport::TransportError;
use pubky_dispatch_core::http::{ErrorCode, RecoveryNotice};
use pubky_dispatch_core::keys::IdentityKey;
use pubky_dispatch_core::records::{
    is_origin, IdentityDoc, SignerBackup, IDENTITY_PATH, SIGNER_BACKUP_PATH,
};
use pubky_dispatch_core::sig::SignedDoc;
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
    /// as for `WalletHost::restore_own_signer`. The two ways to call it without one of them are
    /// below.
    ///
    /// When another installation than that one signs, such as Pubky Ring, this changes nothing
    /// and returns `WalletError::NotSigner`: the host points the user to that app, which starts
    /// the account again. Where no copy of `identity.json` is left anywhere, nothing names a
    /// signer, and this goes on: a missing copy never locks out whoever holds the identity key.
    /// No app is known then, so each one has to connect again, this wallet included, and the
    /// answer names none.
    ///
    /// With no `signer_id`, this device signs from now on, whichever installation signed before,
    /// and the account starts again in the same call: the way on where that installation is gone,
    /// as with a lost phone. Pass none only on the user's own tap to manage the pubky on this
    /// device, the one that calls `WalletHost::take_over_signing`. That call can't take over an
    /// account that is lost. When it fails with the code `dispatch_recovery_required`,
    /// `dispatch_unavailable` or `dispatch_not_found`, the same tap calls this, and the host asks
    /// nothing more. The installation that signed before no longer signs: with its own saved ID
    /// this returns `WalletError::NotSigner` there.
    ///
    /// Without a wallet to answer `NativeWallet::account_loss`, as on a new phone, or while it
    /// answers none, `loss` is none. This then asks the identity's Dispatch, and starts the
    /// account again only where a signed answer says that it is gone: a recovery notice that is
    /// permanent, or that the Dispatch no longer holds the account `identity.json` names there.
    /// Otherwise it signs here as those two calls do, and returns what they return.
    /// `dispatch_origin` is the address the host sets identities up at, as for
    /// `WalletHost::approve_own_enrollment`. It counts only where neither `loss`, a copy of
    /// `identity.json` nor this device's signer records name the identity's Dispatch.
    ///
    /// After a failure, call this again with the same `signer_id` and `loss`, or again with
    /// none: it finishes a start that had begun, and begins no second one. It begins another only
    /// where the first can't end: the Dispatch refused it for good, no longer answers it under
    /// the key it was made for, or lost the account again. Called again after it returned, it
    /// changes nothing. `WalletError::RetryLater` means that the Dispatch or the Homeserver gave
    /// no usable answer for now, as in an outage. `WalletError::UpdateRequired` means that a
    /// newer version of the signer wrote this device's records or the signer's backup: nothing
    /// changes, and the updated app goes on.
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
        signer_id: Option<Vec<u8>>,
        dispatch_origin: String,
        loss: Option<AccountLoss>,
    ) -> Result<LocalSigner, WalletError> {
        let secret = own_secret(identity_secret)?;
        let saved = signer_id.map(|id| fixed(id, "signer id")).transpose()?;
        let told = loss.as_ref().map(|loss| &loss.dispatch_origin);
        if !told
            .into_iter()
            .chain([&dispatch_origin])
            .all(|o| is_origin(o))
        {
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
                dispatch_origin,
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
    /// While this answers a loss, the host offers the start in a pop-up and in its settings. An
    /// outage is never one, however long it lasts, nor is a recovery notice the Dispatch hasn't
    /// called permanent: its operator may still bring the data back. A wallet that another copy
    /// took over from ([`NativeWallet::paused`]) answers none, since that copy is the one to
    /// ask. After the account started again, the next `receive` that follows it ends the loss.
    ///
    /// A Dispatch that lost its mark of the account too gives no notice, so this answers none.
    /// While the wallet's calls answer the code `dispatch_not_found`, the host offers the start
    /// in its settings only, and passes no loss.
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
    /// None to sign here from now on, whichever installation signed before.
    saved: Option<[u8; 16]>,
    /// The host's, for where nothing else names the account's Dispatch.
    dispatch_origin: String,
    /// None to ask the Dispatch.
    loss: Option<AccountLoss>,
}

/// What is lost of an account.
#[derive(Clone, Copy)]
enum Lost {
    /// The account at this generation, which the wallet or the Dispatch's notice names.
    Generation(u64),
    /// All that was delivered to the Dispatch. It doesn't say which generation that was, and a
    /// start it never took isn't lost.
    All,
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
        let origin = self.origin().await?;
        let survey = Signer::survey_provider_loss_with_key(
            self.env.clone(),
            keyring_of(&self.secret)?,
            &origin,
        );
        let survey = Box::pin(survey).await.map_err(map_restore_error)?;
        self.store.finish_leases().await?;
        let lost = match &self.loss {
            Some(loss) => Some(Lost::Generation(loss.generation)),
            None => Box::pin(self.lost_for_good(&origin, &survey)).await?,
        };
        let found = self.found(&survey, lost).await?;
        // Without a loss, all there is to do is to sign here. A start that has begun was made
        // for one.
        let needed = lost.is_some() || found == Found::Begun;
        if found == Found::Begun || !needed {
            if let Some(done) = self.finish(&survey, lost, needed).await? {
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

    /// The Dispatch to ask: the one the loss names, else the one the newest copy of
    /// `identity.json` names, else the host's. A Dispatch the identity was never at says
    /// truthfully that it doesn't host it, which is no loss while another serves the account.
    async fn origin(&self) -> Result<String, WalletError> {
        if let Some(loss) = &self.loss {
            return Ok(loss.dispatch_origin.clone());
        }
        let key = IdentityKey::from_secret(*self.secret.as_bytes());
        let read = |path| async move {
            let file = self.env.homeserver.get(path).await;
            file.map_err(|error| map_restore_error(SignerError::Homeserver(error)))
        };
        let published = read(IDENTITY_PATH)
            .await?
            .and_then(|file| serde_json::from_slice::<SignedDoc>(&file).ok())
            .and_then(|signed| IdentityDoc::verify(&signed, &key.public()).ok());
        let backed_up = read(SIGNER_BACKUP_PATH)
            .await?
            .and_then(|file| serde_json::from_slice::<SignerBackup>(&file).ok())
            .and_then(|backup| backup.open(&key).ok())
            .map(|records| records.identity_doc().clone());
        let newest = published
            .into_iter()
            .chain(backed_up)
            .max_by_key(|doc| (doc.generation(), doc.version()));
        if let Some(newest) = newest {
            return Ok(newest.inbox().url.clone());
        }
        let opened = Signer::open(self.env.clone(), keyring_of(&self.secret)?).await;
        let mut stored = None;
        if let Ok(signer) = opened {
            stored = stored_origin(&signer).ok().flatten();
            let _ = signer.close().await;
        }
        self.store.finish_leases().await?;
        Ok(stored.unwrap_or_else(|| self.dispatch_origin.clone()))
    }

    /// What the Dispatch says stays lost, for a host with no wallet to tell it. None when it
    /// serves the account, fails, or gives a notice its operator may still clear
    /// (Dispatch wire 7.4.15, 7.6). The answer verifies with the key the survey checked.
    ///
    /// A Dispatch that lost its mark of the account too answers `not_found`: it doesn't host
    /// the identity. Once a start stopped after its enrollment, it answers that or `staged`, as
    /// it holds no `identity.json` naming it (Dispatch wire 7.4.15). It is the one the newest
    /// copy names, so the account of that copy is gone. With no copy the identity may never have
    /// had an account, and is set up as new.
    async fn lost_for_good(
        &self,
        origin: &str,
        survey: &KeyRecoverySurvey,
    ) -> Result<Option<Lost>, WalletError> {
        let key = IdentityKey::from_secret(*self.secret.as_bytes());
        let identity = key.public();
        let client = DispatchClient::new(
            origin,
            identity,
            Credentials::Signer {
                identity,
                key: Arc::new(key),
            },
            Some(survey.service_key),
            self.env.transport.clone(),
            self.env.clock.clone(),
        );
        let client = client.map_err(|error| map_signer_error(SignerError::Dispatch(error)))?;
        let error = match client.public_identity().await {
            Ok(_) => return Ok(None),
            Err(error) => error,
        };
        Ok(match &error {
            ClientError::Dispatch {
                code: ErrorCode::RecoveryRequired,
                current,
                ..
            } => RecoveryNotice::from_current(current)
                .ok()
                .filter(|notice| notice.permanent)
                .map(|notice| Lost::Generation(notice.generation)),
            ClientError::Dispatch {
                code: ErrorCode::NotFound | ErrorCode::Staged,
                ..
            } => has_copy(survey).then_some(Lost::All),
            ClientError::Dispatch { .. } => None,
            _ => return Err(map_restore_error(SignerError::Dispatch(error))),
        })
    }

    /// What this device and the newest copy show of a start for this loss. With the ID the
    /// wallet saved, refuses when that copy names another installation than the one with that ID
    /// and the one these records are of.
    async fn found(
        &self,
        survey: &KeyRecoverySurvey,
        lost: Option<Lost>,
    ) -> Result<Found, WalletError> {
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
        let own = |id| match self.saved {
            Some(saved) => id == saved || here.as_ref().is_some_and(|s| s.install_id() == id),
            None => true,
        };
        let another_signs = has_copy(survey) && !own(survey.signer);
        let later = matches!(lost, Some(Lost::Generation(lost)) if survey.generation > lost);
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

    /// Finish the start that has begun, and sign here. `None` when it can't be finished, so
    /// another one is needed: the Dispatch, which just answered the survey, refused it for good,
    /// answers under another key than the one it was made for, or no longer holds the account.
    /// Where nothing shows a loss, `needed` is false, and that failure is the answer.
    async fn finish(
        &self,
        survey: &KeyRecoverySurvey,
        lost: Option<Lost>,
        needed: bool,
    ) -> Result<Option<LocalSigner>, WalletError> {
        let (env, keyring) = (self.env.clone(), keyring_of(&self.secret)?);
        let started = UserAction::started();
        let finished = match self.saved {
            Some(saved) => Box::pin(Signer::restore_own(env, keyring, saved, started)).await,
            None => Box::pin(Signer::take_over_signing(env, keyring, started)).await,
        };
        let mut finished = match finished {
            Ok(finished) => finished,
            Err(error) if !needed => return Err(map_restore_error(error)),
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
        let past_the_loss = match lost {
            Some(Lost::Generation(lost)) => generation > lost,
            // It was delivered just now. A later copy shows that apps are past it already.
            Some(Lost::All) => generation >= survey.generation,
            None => true,
        };
        if recovering(&finished.signer) || !past_the_loss {
            let _ = finished.signer.close().await;
            return Ok(None);
        }
        let (cut_off, replaced) = (finished.cut_off, finished.records_replaced);
        let answer = self.answer(finished.signer, survey, cut_off, replaced);
        answer.await.map(Some)
    }

    /// The answer, once the new generation is on the Homeserver too: an alarm of the lost one
    /// would hold it back there, and a provider loss is the way out of an alarm (Dispatch spec
    /// 12.6). Past that nothing fails the call, whose answer alone names the apps that were
    /// disconnected.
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
            clear_records_replaced(&mut signer).await;
            cut_off.extend(survey.apps.iter().filter_map(|(app, fate)| {
                matches!(fate, AppFate::CertificateNotFound).then_some(*app)
            }));
            let newest = signer.identity_doc().ok().flatten();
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

/// Whether a copy of `identity.json` was found. With none, nothing names a signer.
fn has_copy(survey: &KeyRecoverySurvey) -> bool {
    survey.kind != KeyRecoveryKind::ProviderLoss { lost: None }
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
