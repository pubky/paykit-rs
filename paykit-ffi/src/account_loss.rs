//! Starting the identity's account again after its Dispatch lost the account's data
//! (Dispatch spec 12.6, 12.8; Paykit spec 7.3).

use crate::{
    error::NO_ANSWER,
    fixed,
    self_enroll::{
        clear_records_replaced, keyring_of, map_restore_error, map_signer_error, own_secret,
        paykit_protocols, retry_later, stored_origin, NO_USABLE_ANSWER,
    },
    LocalSigner, NativeWallet, SignerStore, WalletError, WalletHost,
};
use pubky_dispatch_client::app::{AppError, Refusal as AppRefusal};
use pubky_dispatch_client::client::{Credentials, DispatchClient};
use pubky_dispatch_client::error::ClientError;
use pubky_dispatch_client::transport::TransportError;
use pubky_dispatch_core::http::{ErrorCode, NoticeReason, RecoveryNotice};
use pubky_dispatch_core::keys::IdentityKey;
use pubky_dispatch_core::records::{
    is_origin, IdentityDoc, SignerBackup, IDENTITY_PATH, SIGNER_BACKUP_PATH,
};
use pubky_dispatch_core::sig::SignedDoc;
use pubky_dispatch_signer::{
    Alert, AppFate, AppStanding, IdentitySecret, KeyRecoveryConfirmed, KeyRecoveryKind,
    KeyRecoveryStop, KeyRecoverySurvey, RecordsFault, Refusal, RestoredSigner, Signer, SignerEnv,
    SignerError, SignerStatus, UserAction,
};
use std::{collections::BTreeSet, future::Future, pin::Pin, sync::Arc};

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

/// What starting the account again does, which the host shows before the user confirms it
/// (`WalletHost::survey_account_start`).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct AccountStart {
    /// What `WalletHost::start_account_again` takes, unchanged, once the user confirmed.
    pub loss: AccountLoss,
    /// The IDs of the identity's apps that would have to connect again, as things stand now: no
    /// copy of their newest certificate was found, or the copies disagree about it. The start
    /// reads the copies anew, so the `LocalSigner::cut_off` it answers counts, and is what the
    /// host shows in the end.
    pub cut_off: Vec<Vec<u8>>,
}

#[uniffi::export]
impl WalletHost {
    /// What starting the identity's account again would do, for a device whose signer can't go
    /// on. It reads, and changes nothing.
    ///
    /// Offer it only while `WalletHost::restore_own_signer`, `WalletHost::take_over_signing` or
    /// a call for the identity's other apps answers the code `stopped`, or
    /// `WalletHost::start_account_again` does: this device's signer holds an alarm, the Dispatch
    /// serves an older account than one seen elsewhere, or it refused a start this device made
    /// and took a later one. Only a new start ends that. Never offer it for an outage or a call
    /// that was cut off, which the same call made again finishes. The arguments are those of
    /// `WalletHost::start_account_again`.
    ///
    /// Show the apps it names and what the start costs, then call
    /// `WalletHost::start_account_again` with its `loss` on the user's confirmation. The account
    /// starts anew also where the Dispatch still serves it: messages and records it holds that
    /// weren't fetched yet stay behind, attempts still open need a look from the user, and
    /// Allowances and subscriptions from before go on only once the user approved them again.
    ///
    /// It answers `WalletError::NotSigner` and `WalletError::UpdateRequired` as that call does,
    /// and `WalletError::RetryLater` while the Dispatch or the Homeserver gives no usable answer.
    pub async fn survey_account_start(
        &self,
        identity_secret: Vec<u8>,
        signer_id: Option<Vec<u8>>,
        dispatch_origin: String,
    ) -> Result<AccountStart, WalletError> {
        self.starting(identity_secret, signer_id, dispatch_origin, None, |start| {
            Box::pin(async move {
                start.shown().await.map_err(|error| match error {
                    // It only reads, so a request whose answer never came changed nothing. An
                    // answer that came keeps its code and its delay.
                    WalletError::OutcomeUnknown { failure } if failure.code == NO_ANSWER.1 => {
                        retry_later(NO_USABLE_ANSWER)
                    }
                    error => error,
                })
            })
        })
        .await
    }

    /// Start the identity's account again after its Dispatch lost the account's data, on the
    /// user's tap (Dispatch spec 12.6, 12.8; Paykit spec 7.3). It works from whatever this
    /// device holds: the signer's records, older ones, a restore that wasn't finished, records
    /// that no longer read, or none, as on a new phone; and where the identity's
    /// `identity.json` or the signer's backup is missing or doesn't read.
    ///
    /// Call it only when the user taps it, and offer that only while
    /// `NativeWallet::account_loss` answers a loss, which is `loss`, or with the loss that
    /// `WalletHost::survey_account_start` answered, after the user saw what it names. The tap is
    /// the user's confirmation: the host asks nothing more. `signer_id` is the ID the wallet
    /// saved last, as for `WalletHost::restore_own_signer`. The two ways to call it without one
    /// of them are below.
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
    /// device, and no `loss` then, but for one that `WalletHost::survey_account_start` answered
    /// when it was called with none too. With no `loss`, while the Dispatch serves the account,
    /// this does what `WalletHost::take_over_signing` does, which can't take over an account
    /// that is lost. The installation that signed before no longer signs: with its own saved ID
    /// this returns `WalletError::NotSigner` there.
    ///
    /// Without a wallet to answer `NativeWallet::account_loss`, as on a new phone, or while it
    /// answers none, `loss` is none. This then asks the identity's Dispatch, and starts the
    /// account again only where a signed answer says that it is gone: a recovery notice that is
    /// permanent, that the Dispatch no longer holds the account `identity.json` names there, or
    /// an earlier version of the account than `identity.json` shows, back to which it went.
    /// Otherwise it signs here as those two calls do, and returns what they return.
    ///
    /// `dispatch_origin` is the address the host sets identities up at, as for
    /// `WalletHost::approve_own_enrollment`. It counts only where neither `loss`, a copy of
    /// `identity.json` nor this device's signer records name the identity's Dispatch.
    ///
    /// After a failure, call this again with the same `signer_id` and `loss`, or again with
    /// none: it finishes a start that had begun, and begins no second one. It begins another only
    /// where the first can't end: the Dispatch refused it for good and took no later one, no
    /// longer answers it under the key it was made for, went back to an earlier version, or lost
    /// the account again. An account that a start gave is lost again only once the notice for it
    /// is permanent, or the Dispatch holds nothing of it. Called again after it returned, it
    /// changes nothing.
    ///
    /// `WalletError::RetryLater` means that the Dispatch or the Homeserver gave no usable answer
    /// for now, as in an outage, or that the operator may still bring back an account that a
    /// start gave. It also means that every copy of `identity.json` is older than the loss: each
    /// call then gets one generation further. `WalletError::UpdateRequired` means that a newer
    /// version of the signer wrote this device's records or the signer's backup: nothing
    /// changes, and the updated app goes on.
    ///
    /// Save the returned signer ID as after a restore. Then the wallet calls
    /// `NativeWallet::receive` and `NativeWallet::finish_reconciliation`, as after every provider
    /// loss. Money, contacts and history stay. A payment from before the loss is made only by
    /// hand, after the user saw that it may already be paid. The first such payment of a
    /// subscription confirms it for its later periods. An Allowance from before the loss pays
    /// nothing until the user resumes it once; one that offers no resume is set up anew.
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
        self.starting(identity_secret, signer_id, dispatch_origin, loss, |start| {
            Box::pin(async move { start.run().await })
        })
        .await
    }
}

/// What one call answers about a start.
type Started<T> = Pin<Box<dyn Future<Output = Result<T, WalletError>> + Send>>;

impl WalletHost {
    /// Run `call` on the start these arguments name, one at a time on this device.
    async fn starting<T: Send + 'static>(
        &self,
        identity_secret: Vec<u8>,
        signer_id: Option<Vec<u8>>,
        dispatch_origin: String,
        loss: Option<AccountLoss>,
        call: impl FnOnce(StartAgain) -> Started<T> + Send + 'static,
    ) -> Result<T, WalletError> {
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
            let answer = call(start).await;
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

/// What the Homeserver and this device hold of the account, read before its Dispatch is asked.
struct Held {
    /// The account's Dispatch. The survey, each question about the account and the declaration
    /// all go to this one.
    origin: String,
    /// The generation of the copy or the loss that names it, zero where neither does.
    generation: u64,
    /// The newest generation a Dispatch is known to have taken, zero with none: the published
    /// copy's or that of this device's records. The signer's backup is written before the
    /// delivery, so it doesn't tell, and nor do records restored from one in the middle of a
    /// start.
    delivered: u64,
    /// Whether the Homeserver shows an `identity.json`, which it does only past a delivery.
    published: bool,
    /// The generation and version of that one, where it names this Dispatch.
    shown: Option<(u64, u64)>,
    /// The service keys the copies name there. An account that hasn't followed a change of the
    /// service's key still answers under the earlier one (Dispatch spec 12.5), which the newest
    /// copy needn't name: the signer's backup is written before the delivery.
    service_keys: BTreeSet<[u8; 32]>,
    /// The installation this device's signer records are of, where they read.
    install: Option<[u8; 16]>,
    /// The apps these records revoke and hold no certificate of. A start that stopped found none,
    /// and the survey only shows them as revoked since. An app that another installation approved
    /// can be listed here without its certificate too, but isn't revoked for that.
    unheld: Vec<[u8; 16]>,
    /// Whether these records hold a start its Dispatch hasn't taken.
    pending: bool,
    /// Whether these records don't read, so that a start replaces them.
    unreadable: bool,
}

impl Held {
    /// Whether a Dispatch that serves the version at `place` went back on one it had taken.
    fn went_back_to(&self, place: (u64, u64)) -> bool {
        self.shown.is_some_and(|shown| place < shown)
    }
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

/// What the Dispatch answers about the account, to a request signed for this one question.
enum Told {
    /// It serves the account, at this generation and version.
    Serves((u64, u64)),
    /// It can't serve it: it gives a recovery notice for this generation (Dispatch wire 7.6).
    /// A notice that doesn't read or is about an earlier generation, or a copy of
    /// `identity.json` that the identity key didn't sign, is held as one for the newest
    /// generation it is known to have taken, which its operator may still clear.
    Notice { generation: u64, permanent: bool },
    /// It holds no version of it: an enrollment waits for one where `enrolled`, else it holds
    /// nothing at all.
    Nothing { enrolled: bool },
}

impl StartAgain {
    /// What the start would do. It names lost the generation the Dispatch serves or told, not a
    /// later one that only a cut-off start shows, so a start that can still be finished is.
    async fn shown(&self) -> Result<AccountStart, WalletError> {
        let (held, survey) = self.look().await?;
        let (generation, reason) = match self.ask(&held, &survey).await? {
            Told::Serves((generation, _)) => (generation, AccountLossReason::DataContradicts),
            Told::Notice {
                generation,
                permanent: true,
            } => (generation, AccountLossReason::DataLost),
            Told::Notice { .. } => return Err(retry_later("the account may still come back")),
            Told::Nothing { .. } => (survey.generation, AccountLossReason::DataLost),
        };
        let mut cut_off = disconnected(&held, &survey);
        cut_off.sort_unstable();
        cut_off.dedup();
        Ok(AccountStart {
            loss: AccountLoss {
                dispatch_origin: held.origin,
                generation,
                reason,
            },
            cut_off: cut_off.into_iter().map(Vec::from).collect(),
        })
    }

    /// Start the account again, or sign here where nothing is lost.
    ///
    /// A later generation leaves behind what the Dispatch serves, so it opens only with the loss
    /// the user confirmed, or where the Dispatch, asked in this call, says that the account is
    /// gone or shows an older version than the Homeserver, where `identity.json` goes only after
    /// the delivery ([`StartAgain::lost_for_good`]). Nothing else shows a loss: not a later start
    /// in the signer's backup, not another body on the Homeserver, not an alarm, and not an error
    /// on the way.
    async fn run(&self) -> Result<LocalSigner, WalletError> {
        // It reads only, from whatever the store holds, and asks the Dispatch first: in an
        // outage nothing changes, and past it the Dispatch is known to answer.
        let (held, mut survey) = self.look().await?;
        let lost = match &self.loss {
            Some(loss) => Some(Lost::Generation(loss.generation)),
            None => Box::pin(self.lost_for_good(&held, &survey)).await?,
        };
        // Without a loss, all there is to do is to sign here. A start these records hold was
        // made for one.
        let needed = lost.is_some() || held.pending;
        let later = matches!(lost, Some(Lost::Generation(lost)) if survey.generation > lost);
        let mut cut_off = disconnected(&held, &survey);
        if held.pending || later || !needed {
            if let Some(done) = self.finish(&held, &survey, lost, needed).await? {
                return Ok(done);
            }
            self.store.finish_leases().await?;
            // The next start is built on what is there now. This call may have signed another
            // version meanwhile, which no longer lists the apps it cut off. Another installation
            // may have taken over, and is then the one that signs.
            let (now, next) = self.look().await?;
            cut_off.extend(disconnected(&now, &next));
            survey = next;
        } else if self.loss.is_some() {
            // The copies can be older than what the Dispatch took last. Without a loss given it
            // was asked already.
            let changed = retry_later("the account changed while it was read");
            self.not_served(&held, &survey, lost, changed).await?;
        }
        // The user's tap is the confirmation.
        let confirmed = KeyRecoveryConfirmed::shown_and_confirmed(&survey, &[]);
        let declared = Signer::declare_provider_loss_with_key(
            self.env.clone(),
            keyring_of(&self.secret)?,
            confirmed,
        );
        // The copies can all be older than the loss the wallet or the Dispatch names. The next
        // call starts from this one, so it gets past that loss. Until then a Dispatch that kept
        // its mark of the lost generation refuses each start with its notice.
        let behind = || retry_later("the account has to start again at a later generation still");
        let signer = Box::pin(declared).await.map_err(|error| match error {
            SignerError::Dispatch(told) if told.code() == Some(ErrorCode::RecoveryRequired) => {
                behind()
            }
            error => map_restore_error(error),
        })?;
        // The alarms the signer held ended when it declared the loss (Dispatch spec 12.8).
        let generation = generation_of(&signer);
        if !matches!(generation, Ok(generation) if past_the_loss(lost, &survey, generation)) {
            let _ = signer.close().await;
            return Err(generation.err().unwrap_or_else(behind));
        }
        Ok(self.answer(signer, cut_off, held.unreadable).await)
    }

    /// Read what there is of the account ([`StartAgain::held`]), and survey what a start would
    /// do there. Each start is built on one look, so this is where another installation that
    /// signs is told: with the ID the wallet saved, only that installation or the one this
    /// device's records are of starts the account again.
    async fn look(&self) -> Result<(Held, KeyRecoverySurvey), WalletError> {
        let held = self.held().await?;
        let survey = self.survey(&held).await?;
        let own = |saved| survey.signer == saved || held.install == Some(survey.signer);
        if has_copy(&survey) && !self.saved.is_none_or(own) {
            return Err(WalletError::NotSigner);
        }
        Ok((held, survey))
    }

    /// Survey what a start at the account's Dispatch would do. It reads only.
    async fn survey(&self, held: &Held) -> Result<KeyRecoverySurvey, WalletError> {
        let (env, keyring) = (self.env.clone(), keyring_of(&self.secret)?);
        let survey = Signer::survey_provider_loss_with_key(env, keyring, &held.origin);
        let survey = Box::pin(survey).await.map_err(map_restore_error)?;
        self.store.finish_leases().await?;
        Ok(survey)
    }

    /// Read the published `identity.json`, the signer's backup and this device's signer records.
    /// Whichever is newest of them and the loss names the account's Dispatch, else the host does.
    /// The Homeserver can show files from before the account went on elsewhere, and a Dispatch
    /// the identity left or was never at says truthfully that it doesn't host it, which is no
    /// loss while another serves the account.
    async fn held(&self) -> Result<Held, WalletError> {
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

        let (mut stored, mut begun, mut first) = (None, None, None);
        let (mut install, mut unheld, mut unreadable) = (None, Vec::new(), false);
        match Signer::open(self.env.clone(), keyring_of(&self.secret)?).await {
            Ok(signer) => {
                stored = signer.identity_doc().ok().flatten();
                first = stored_origin(&signer).ok().flatten();
                install = Some(signer.install_id());
                for app in signer.apps().unwrap_or_default() {
                    let revoked = matches!(app.standing, AppStanding::Revoking { .. });
                    if revoked && app.cert.is_none() {
                        unheld.push(app.app_id);
                    }
                }
                if let SignerStatus::Recovering { origin }
                | SignerStatus::RecoveryRefused { origin } = signer.status()
                {
                    begun = Some(origin);
                }
                let _ = signer.close().await;
            }
            Err(SignerError::Refused(Refusal::NotSetUp)) => {}
            Err(
                SignerError::StoredData(_)
                | SignerError::Records(
                    RecordsFault::Undecodable { .. }
                    | RecordsFault::OtherIdentity
                    | RecordsFault::Incomplete
                    | RecordsFault::Damaged(_),
                ),
            ) => unreadable = true,
            Err(error) => return Err(map_signer_error(error)),
        }
        self.store.finish_leases().await?;

        let generation = |doc: &Option<IdentityDoc>| doc.as_ref().map_or(0, |d| d.generation());
        let pending = begun.is_some();
        let taken = if pending { 0 } else { generation(&stored) };
        let delivered = generation(&published).max(taken);
        let mut named: Vec<(u64, u64, String)> = Vec::new();
        if let Some(loss) = &self.loss {
            named.push((loss.generation, u64::MAX, loss.dispatch_origin.clone()));
        }
        if let Some(origin) = begun {
            // Past the generation these records were at.
            named.push((generation(&stored).saturating_add(1), 0, origin));
        }
        let docs = [published, backed_up, stored];
        let place = |doc: &IdentityDoc| (doc.generation(), doc.version(), doc.inbox().url.clone());
        named.extend(docs.iter().flatten().map(place));
        let (generation, _, origin) = named.into_iter().max().unwrap_or_else(|| {
            let host = || self.dispatch_origin.clone();
            (0, 0, first.unwrap_or_else(host))
        });
        let there = |doc: &&IdentityDoc| doc.inbox().url == origin;
        let shown = docs[0].as_ref().filter(there).map(place_of);
        let service_keys = docs
            .iter()
            .flatten()
            .filter(there)
            .map(|doc| doc.inbox().service_key)
            .collect();
        Ok(Held {
            origin,
            generation,
            delivered,
            published: docs[0].is_some(),
            shown,
            service_keys,
            install,
            unheld,
            pending,
            unreadable,
        })
    }

    /// Ask the Dispatch about the account. Only an answer to a request signed for this question
    /// counts, so that no earlier one can be shown again (Dispatch wire 7.4.15, 7.6). It is
    /// signed with the key the survey checked or, for an account that hasn't followed a change
    /// of it, an earlier one a copy names (Dispatch spec 12.5).
    async fn ask(&self, held: &Held, survey: &KeyRecoverySurvey) -> Result<Told, WalletError> {
        let failed = |error| map_restore_error(SignerError::Dispatch(error));
        let unread = Told::Notice {
            generation: held.delivered,
            permanent: false,
        };
        let now = self.client(held, survey.service_key)?;
        let seen = now.observe_account().await.map_err(failed)?;
        let Some(created) = seen.body().created else {
            return Ok(Told::Nothing { enrolled: false });
        };
        let mut answer = now
            .with_account_created(created)
            .map_err(failed)?
            .apps()
            .await;
        let checked = |key: &&[u8; 32]| **key == survey.service_key;
        for earlier in held.service_keys.iter().filter(|key| !checked(key)) {
            if !matches!(answer, Err(ClientError::BadServiceSignature { .. })) {
                break;
            }
            let client = self.client(held, *earlier)?.with_account_created(created);
            answer = client.map_err(failed)?.apps().await;
        }
        match answer {
            Ok(answer) => {
                let identity = IdentityKey::from_secret(*self.secret.as_bytes()).public();
                let Some(signed) = &answer.identity else {
                    return Ok(Told::Nothing { enrolled: true });
                };
                let Ok(doc) = IdentityDoc::verify(signed, &identity) else {
                    return Ok(unread);
                };
                let (place, signs) = (place_of(&doc), doc.body().signer);
                // The copies here can be older than another installation's take-over, or show
                // a version the Dispatch refused. One it went back to names no signer.
                let own = |saved| signs == saved || held.install == Some(signs);
                if !held.went_back_to(place) && !self.saved.is_none_or(own) {
                    return Err(WalletError::NotSigner);
                }
                Ok(Told::Serves(place))
            }
            Err(ClientError::Dispatch {
                code: ErrorCode::RecoveryRequired,
                current,
                ..
            }) => match RecoveryNotice::from_current(&current) {
                // From before a generation the account is known to have reached: it says nothing
                // about that one.
                Ok(notice)
                    if notice.generation < held.delivered
                        && notice.reason != NoticeReason::MarkLost =>
                {
                    Ok(unread)
                }
                Ok(notice) => Ok(Told::Notice {
                    generation: notice.generation.max(held.delivered),
                    permanent: notice.permanent,
                }),
                Err(_) => Ok(unread),
            },
            Err(ClientError::Dispatch {
                code: ErrorCode::Staged,
                ..
            }) => Ok(Told::Nothing { enrolled: true }),
            // The mark an enrollment left without its account, which that answer counts as no
            // account while the question before it names one (Dispatch account binding 1.1), or
            // an account erased between the two.
            Err(error) if error.is_not_hosted() => Ok(Told::Nothing { enrolled: false }),
            Err(error) => Err(failed(error)),
        }
    }

    /// A client that signs as the account's signer, for the Dispatch that `held` names.
    fn client(&self, held: &Held, service_key: [u8; 32]) -> Result<DispatchClient, WalletError> {
        let key = IdentityKey::from_secret(*self.secret.as_bytes());
        let identity = key.public();
        let client = DispatchClient::new(
            &held.origin,
            identity,
            Credentials::Signer {
                identity,
                key: Arc::new(key),
            },
            Some(service_key),
            self.env.transport.clone(),
            self.env.clock.clone(),
        );
        client.map_err(|error| map_signer_error(SignerError::Dispatch(error)))
    }

    /// What the Dispatch says stays lost, for a host with no wallet to tell it. None when it
    /// serves the account, or gives a notice its operator may still clear (Dispatch wire 7.6).
    ///
    /// One that serves an earlier version than the Homeserver shows went back on what it had
    /// taken. A wallet stops over that ([`AccountLossReason::DataContradicts`]), and signing
    /// there would undo what came after, so only a later generation goes on.
    ///
    /// A Dispatch that lost its mark of the account too holds nothing of it. That is a loss only
    /// of the account the newest copy names there. With no copy the identity may never have had
    /// an account, and is set up as new. One that only the survey found, as in records that read
    /// in part, may be at another Dispatch. And a first version the Homeserver doesn't show,
    /// where an enrollment waits for one, is a set-up to finish, as for a restore.
    async fn lost_for_good(
        &self,
        held: &Held,
        survey: &KeyRecoverySurvey,
    ) -> Result<Option<Lost>, WalletError> {
        let known = has_copy(survey) && held.generation >= survey.generation;
        let first = !held.published && survey.version == 1;
        Ok(match self.ask(held, survey).await? {
            Told::Notice {
                generation,
                permanent: true,
            } => Some(Lost::Generation(generation)),
            Told::Serves(place) if held.went_back_to(place) => held
                .shown
                .map(|(generation, _)| Lost::Generation(generation)),
            Told::Nothing { enrolled } if known && !(enrolled && first) => Some(Lost::All),
            Told::Serves(_) | Told::Notice { .. } | Told::Nothing { .. } => None,
        })
    }

    /// Finish the start that has begun, and sign here. `None` when it can't be finished, so
    /// another one is needed ([`StartAgain::another_start`]). Where nothing shows a loss,
    /// `needed` is false: this only signs here, and a failure is the answer.
    async fn finish(
        &self,
        held: &Held,
        survey: &KeyRecoverySurvey,
        lost: Option<Lost>,
        needed: bool,
    ) -> Result<Option<LocalSigner>, WalletError> {
        let settled = match self.sign_here().await? {
            Ok(finished) => settle(finished).await,
            Err(error) => Err(error),
        };
        let finished = match settled {
            Ok(finished) => finished,
            Err(error) if !needed => return Err(map_restore_error(error)),
            Err(error) => {
                self.another_start(held, survey, lost, error).await?;
                return Ok(None);
            }
        };
        // With nothing lost, the generation the signer went on at is the account's. It can be the
        // one from before a start that the signer's backup or these records hold: that start
        // never took effect, and the Dispatch serves the account from before it (Dispatch spec
        // 12.8).
        let past = match lost {
            Some(_) => past_the_loss(lost, survey, generation_of(&finished.signer)?),
            None => true,
        };
        if recovering(&finished.signer) || !past {
            let refused = matches!(
                finished.signer.status(),
                SignerStatus::RecoveryRefused { .. }
            );
            let _ = finished.signer.close().await;
            // The next call finds the start here, and goes on with it.
            let waits = map_signer_error(Refusal::FlowInProgress.into());
            if !needed {
                return Err(waits);
            }
            // The signer returns a start the Dispatch refused for good as it is, without asking
            // whether a later one was taken meanwhile. No call goes on from there by itself.
            if refused {
                if let Told::Serves((generation, _)) = self.ask(held, survey).await? {
                    if lost.is_none() || past_the_loss(lost, survey, generation) {
                        return Err(AppError::Refused(AppRefusal::Stopped).into());
                    }
                }
            }
            self.not_served(held, survey, lost, waits).await?;
            return Ok(None);
        }
        let mut cut_off = finished.cut_off;
        cut_off.extend(disconnected(held, survey));
        let answer = self.answer(finished.signer, cut_off, finished.records_replaced);
        Ok(Some(answer.await))
    }

    /// Sign here as `WalletHost::restore_own_signer` and `WalletHost::take_over_signing` do.
    async fn sign_here(&self) -> Result<Result<RestoredSigner, SignerError>, WalletError> {
        let (env, keyring) = (self.env.clone(), keyring_of(&self.secret)?);
        let started = UserAction::started();
        Ok(match self.saved {
            Some(saved) => Box::pin(Signer::restore_own(env, keyring, saved, started)).await,
            None => Box::pin(Signer::take_over_signing(env, keyring, started)).await,
        })
    }

    /// Whether the start that failed with `error` can't be finished, so that another one is
    /// made, which leaves its generation behind. The error where trying again may finish it.
    ///
    /// Only what the Dispatch signed ends a start: its word that it doesn't serve the start
    /// after it refused it, or answered under another key than the one the start was made for.
    /// So does a known loss, where the signer stops at an alarm or at a Dispatch that went back.
    /// An outage never does, however long it lasts.
    async fn another_start(
        &self,
        held: &Held,
        survey: &KeyRecoverySurvey,
        lost: Option<Lost>,
        error: SignerError,
    ) -> Result<(), WalletError> {
        let ends = match &error {
            SignerError::Alarm(_)
            | SignerError::Refused(Refusal::KeyRecovery(KeyRecoveryStop::ServiceBehind {
                ..
            })) if lost.is_some() => Some(true),
            // A `5xx` with no signature is an intermediary's, or the Dispatch's in an outage.
            SignerError::Alarm(_)
            | SignerError::Dispatch(ClientError::BadServiceSignature { status: 500.. }) => {
                Some(false)
            }
            SignerError::Dispatch(
                ClientError::BadServiceSignature { .. }
                | ClientError::Transport(TransportError::UnreadableSignedHeader { .. }),
            )
            | SignerError::Refused(Refusal::KeyRecovery(
                KeyRecoveryStop::NotServing | KeyRecoveryStop::DispatchCopy,
            )) => Some(true),
            // Its answer to the delivery holds a copy that the identity key didn't sign.
            SignerError::InvalidData(_) => Some(true),
            // The enrollment was signed for a mark or an absence that is gone (Dispatch account
            // binding 3), and the signer renews what it can by itself.
            SignerError::Dispatch(ClientError::Dispatch {
                code: ErrorCode::Conflict,
                current,
                ..
            }) if current.get("binding").is_some() => Some(true),
            _ => None,
        };
        let error = map_restore_error(error);
        let ends = ends.unwrap_or(matches!(
            error,
            WalletError::Recovery { .. } | WalletError::Permanent { .. }
        ));
        if !ends {
            return Err(error);
        }
        self.not_served(held, survey, lost, error).await
    }

    /// Ask the Dispatch before another start is made, over one that wasn't finished or over the
    /// account the wallet's loss names: that start leaves behind whatever the Dispatch holds.
    /// `error` where it serves the account past the loss, or serves it at all with nothing lost:
    /// a start the operator had the account back after, or one whose answer got lost, leaves
    /// nothing to start again.
    ///
    /// A notice that isn't permanent is about data the operator may still bring back. It allows
    /// a start only for a generation that is given up already: one the loss covers or, with no
    /// loss known, one that the start in these records leaves behind.
    async fn not_served(
        &self,
        held: &Held,
        survey: &KeyRecoverySurvey,
        lost: Option<Lost>,
        error: WalletError,
    ) -> Result<(), WalletError> {
        match self.ask(held, survey).await? {
            Told::Serves((generation, _))
                if lost.is_none() || past_the_loss(lost, survey, generation) =>
            {
                Err(error)
            }
            Told::Notice {
                generation,
                permanent: false,
            } => match lost {
                Some(_) if past_the_loss(lost, survey, generation) => {
                    Err(retry_later("the account may still come back"))
                }
                None if !left_behind(survey, generation) => Err(error),
                Some(_) | None => Ok(()),
            },
            Told::Serves(_) | Told::Notice { .. } | Told::Nothing { .. } => Ok(()),
        }
    }

    /// The answer, once the new generation is on the Homeserver too, with the apps that may have
    /// been `cut_off`. Nothing fails the call past that, whose answer alone names them.
    async fn answer(
        &self,
        mut signer: Signer,
        mut cut_off: Vec<[u8; 16]>,
        records_replaced: bool,
    ) -> LocalSigner {
        // Also of a restore these records hold that never told it.
        let records_replaced =
            records_replaced || signer.alerts().contains(&Alert::RecordsReplaced);
        // One that is still listed stays connected, unless its removal only waits to be sent.
        // Read before the alert is cleared: after a write that failed the signer doesn't tell.
        let newest = signer.identity_doc().ok().flatten();
        cut_off.retain(|app| {
            let listed = newest
                .as_ref()
                .is_some_and(|doc| doc.listed_cert(app).is_some());
            !listed || removal_waits(&signer, app)
        });
        cut_off.sort_unstable();
        cut_off.dedup();
        clear_records_replaced(&mut signer).await;
        let answer = LocalSigner {
            signer_id: signer.install_id().into(),
            cut_off: cut_off.into_iter().map(Vec::from).collect(),
            records_replaced,
        };
        // The account started again whether or not its records close in time.
        let _ = signer.close().await;
        answer
    }
}

/// The generation and version of `doc`.
fn place_of(doc: &IdentityDoc) -> (u64, u64) {
    (doc.generation(), doc.version())
}

/// Whether a copy of `identity.json` was found. With none, nothing names a signer.
fn has_copy(survey: &KeyRecoverySurvey) -> bool {
    survey.kind != KeyRecoveryKind::ProviderLoss { lost: None }
}

/// The apps that a start built on `survey` disconnects, or that the one these records hold did:
/// no copy of their certificate was found.
fn disconnected(held: &Held, survey: &KeyRecoverySurvey) -> Vec<[u8; 16]> {
    let unfound = |(app, fate): &([u8; 16], AppFate)| {
        matches!(fate, AppFate::CertificateNotFound).then_some(*app)
    };
    let unfound = survey.apps.iter().filter_map(unfound);
    unfound.chain(held.unheld.iter().copied()).collect()
}

/// Whether `generation` is one that the start in progress in this device's records leaves behind.
/// `survey` would declare lost the generation that start gives, or a later one that a copy shows.
/// With no copy anywhere that start never signed a version, so no Dispatch took it.
fn left_behind(survey: &KeyRecoverySurvey, generation: u64) -> bool {
    !matches!(survey.kind, KeyRecoveryKind::ProviderLoss { lost: Some(next) } if next <= generation)
}

/// Whether an account at `generation` is one started again after the loss.
fn past_the_loss(lost: Option<Lost>, survey: &KeyRecoverySurvey, generation: u64) -> bool {
    match lost {
        Some(Lost::Generation(lost)) => generation > lost,
        // A later copy shows that apps are past it already.
        Some(Lost::All) | None => generation >= survey.generation,
    }
}

/// The generation of the newest version a Dispatch took from `signer`, zero with none.
fn generation_of(signer: &Signer) -> Result<u64, WalletError> {
    let newest = signer.identity_doc().map_err(map_signer_error)?;
    Ok(newest.map_or(0, |doc| doc.generation()))
}

/// Go on with a start the restored signer holds: it is returned also when the delivery failed,
/// and the same step made once more says why.
async fn settle(mut restored: RestoredSigner) -> Result<RestoredSigner, SignerError> {
    if matches!(restored.signer.status(), SignerStatus::Recovering { .. }) {
        if let Err(error) = restored.signer.resume().await {
            let _ = restored.signer.close().await;
            return Err(error);
        }
    }
    Ok(restored)
}

/// Whether `signer` holds a start its Dispatch hasn't taken.
fn recovering(signer: &Signer) -> bool {
    matches!(
        signer.status(),
        SignerStatus::Recovering { .. } | SignerStatus::RecoveryRefused { .. }
    )
}

/// Whether the Dispatch couldn't be told yet that `app` is removed. The signer tells it on a
/// later run (Dispatch spec 12.2).
fn removal_waits(signer: &Signer, app: &[u8; 16]) -> bool {
    signer
        .alerts()
        .iter()
        .any(|alert| matches!(alert, Alert::RevocationPending { app_id, .. } if app_id == app))
}
