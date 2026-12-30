//! Self-enrollment approval for apps that hold the user's Pubky identity key
//! (Paykit spec 3.1, 3.2; Dispatch spec 12.1).

use crate::{fixed, runtime::SIGNER_TURN_LIMIT, AppScope, SignerStore, WalletError, WalletHost};
use paykit_sdk::PaykitError;
use pubky_dispatch_client::{
    app::{AppError, HomeserverReader, HomeserverWriter, Refusal as AppRefusal},
    error::{ClientError, StoreError},
    store::StoreHandle,
    transport::{BoxFuture, TransportError},
};
use pubky_dispatch_core::{
    records::{check_caps, is_origin, AppRequest, AuthRequest, PathAccess},
    sig::SignedDoc,
};
use pubky_dispatch_signer::{
    AddOutcome, Alert, Homeserver, IdentityKeyring, IdentitySecret, KeyError, KeyRecoveryStop,
    Protocols, RecordsFault, Refusal as SignerRefusal, SecretVault, Signer, SignerEnv, SignerError,
    SignerStatus, UserAction, VaultError,
};
use std::{fmt, sync::Arc};
use tokio::sync::OwnedMutexGuard;
use zeroize::Zeroizing;

/// Result of reviewing and approving this app's own enrollment with the identity key
/// (Paykit spec 3.1, 3.2; Dispatch spec 12.1).
#[derive(uniffi::Record)]
pub struct SelfEnrollmentApproval {
    /// The 32-byte Ed25519 public key of the identity that approved the enrollment.
    pub identity: Vec<u8>,
    /// The companion approval claim bytes to pass to `WalletEnrollment::accept_approval`.
    pub claim: Vec<u8>,
    /// The Homeserver capabilities granted by the approval (Dispatch spec 12.1).
    pub caps: String,
    /// The 16-byte signer ID of this installation, which `identity.json` names while it signs
    /// (Dispatch spec 4.3). Save it in the wallet's own backup, beside the identity key, as
    /// soon as the call returns: `WalletHost::restore_own_signer` asks for it. It is no secret.
    pub signer_id: Vec<u8>,
}

/// This installation as the identity's signer, once `WalletHost::restore_own_signer` or
/// `WalletHost::take_over_signing` returned (Dispatch spec 12.8). Beside the ID, these are facts
/// for a status in the list of the identity's apps, never for a question.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct LocalSigner {
    /// This installation's signer ID, to save as `SelfEnrollmentApproval::signer_id`.
    pub signer_id: Vec<u8>,
    /// The 16-byte App IDs of the apps that were disconnected, since no copy of their newest
    /// certificate was found, or the copies disagree about it. The host shows that each must
    /// connect again, at once: only this answer names them.
    pub cut_off: Vec<Vec<u8>>,
    /// Whether this device's signer records no longer read or verified and were replaced, by
    /// this call or by an earlier one that failed; a later answer can say it once more. The host
    /// shows that an app's removal or approval that wasn't finished may be lost with them, so
    /// the user can look at the list and do it again.
    pub records_replaced: bool,
}

impl fmt::Debug for SelfEnrollmentApproval {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SelfEnrollmentApproval")
            .field("identity_bytes", &self.identity.len())
            .field("claim_bytes", &self.claim.len())
            .field("caps", &self.caps)
            .field("signer_id_bytes", &self.signer_id.len())
            .finish()
    }
}

/// Single-call in-memory vault holding the identity secret for this approval call only.
/// `IdentitySecret` zeroizes its bytes on drop; the secret is never written to the store.
struct EphemeralVault(IdentitySecret);

impl SecretVault for EphemeralVault {
    fn load(&self) -> Result<Option<IdentitySecret>, VaultError> {
        Ok(Some(self.0.clone()))
    }

    fn add(&self, _: &IdentitySecret) -> Result<AddOutcome, VaultError> {
        Ok(AddOutcome::Occupied)
    }

    fn delete(&self, _: &IdentitySecret) -> Result<(), VaultError> {
        Ok(())
    }
}

/// The 32-byte identity secret given for one call, whose bytes are zeroized.
pub(crate) fn own_secret(identity_secret: Vec<u8>) -> Result<IdentitySecret, WalletError> {
    IdentitySecret::from_slice(&Zeroizing::new(identity_secret))
        .map_err(|_| WalletError::invalid("identity secret"))
}

/// The keyring of `secret`, held for one call.
pub(crate) fn keyring_of(secret: &IdentitySecret) -> Result<IdentityKeyring, WalletError> {
    IdentityKeyring::open(Arc::new(EphemeralVault(secret.clone())))
        .map_err(SignerError::from)
        .map_err(map_signer_error)
}

/// The keyring of a 32-byte identity secret given for one call, whose bytes are zeroized.
pub(crate) fn own_keyring(identity_secret: Vec<u8>) -> Result<IdentityKeyring, WalletError> {
    keyring_of(&own_secret(identity_secret)?)
}

/// Adapts [`WalletHost`]'s Homeserver reader and writer for [`SignerEnv`].
struct SignerHomeserver {
    identity: [u8; 32],
    reader: Arc<dyn HomeserverReader>,
    writer: Arc<dyn HomeserverWriter>,
}

impl Homeserver for SignerHomeserver {
    fn get(&self, path: &str) -> BoxFuture<'_, Result<Option<Vec<u8>>, TransportError>> {
        let path = path.to_owned();
        Box::pin(async move { self.reader.get(self.identity, path, None).await })
    }

    fn put(&self, path: &str, bytes: Vec<u8>) -> BoxFuture<'_, Result<(), TransportError>> {
        let path = path.to_owned();
        Box::pin(async move { self.writer.put(self.identity, path, bytes).await })
    }

    fn delete(&self, path: &str) -> BoxFuture<'_, Result<(), TransportError>> {
        let path = path.to_owned();
        Box::pin(async move { self.writer.delete(self.identity, path).await })
    }
}

/// Why a call about the account is to be made again.
pub(crate) const NO_USABLE_ANSWER: &str =
    "no usable answer about the account came from the service";

/// A failure of the signer that a later call may pass.
pub(crate) fn retry_later(reason: &str) -> WalletError {
    PaykitError::from(paykit_sdk::Refusal::DispatchUnavailable(reason.into())).into()
}

/// The failure of a restore. An answer that can't be checked to be the service's, such as a
/// proxy's `503` or one whose signed headers don't read, or whose copy of `identity.json` the
/// identity key didn't sign, is one to try again: the same call finishes whatever a request
/// before it changed (Dispatch spec 12.8).
pub(crate) fn map_restore_error(error: SignerError) -> WalletError {
    match error {
        SignerError::Dispatch(
            ClientError::BadServiceSignature { .. }
            | ClientError::Transport(TransportError::UnreadableSignedHeader { .. }),
        )
        | SignerError::InvalidData(_) => retry_later(NO_USABLE_ANSWER),
        error => map_signer_error(error),
    }
}

pub(crate) fn map_signer_error(error: SignerError) -> WalletError {
    match error {
        SignerError::Store(store) => store.into(),
        SignerError::Homeserver(transport) => PaykitError::Homeserver(transport).into(),
        SignerError::Dispatch(client) => AppError::Dispatch(client).into(),
        SignerError::Key(KeyError::Crypto(_)) => WalletError::RandomUnavailable,
        SignerError::Key(_) => WalletError::invalid("identity secret"),
        // The device's records don't read or verify, which a restore repairs.
        SignerError::StoredData(_)
        | SignerError::Records(
            RecordsFault::Undecodable { .. }
            | RecordsFault::OtherIdentity
            | RecordsFault::Incomplete
            | RecordsFault::Damaged(_),
        ) => WalletError::SignerRestoreRequired,
        // A newer version of the signer wrote the device's records, the signer's backup or
        // `identity.json`: only the updated app goes on (Dispatch spec 12.8).
        SignerError::Records(RecordsFault::InvalidHeader)
        | SignerError::Refused(SignerRefusal::WrittenByLaterVersion) => WalletError::UpdateRequired,
        SignerError::Records(_) => StoreError::Corrupt.into(),
        SignerError::Refused(
            SignerRefusal::AppRequest { .. }
            | SignerRefusal::Scopes(_)
            | SignerRefusal::UnknownScopes { .. }
            | SignerRefusal::ProtocolRule { .. }
            | SignerRefusal::NotDeclinable { .. }
            | SignerRefusal::ApprovalChanged
            | SignerRefusal::CutOff,
        )
        | SignerError::InvalidData(_)
        | SignerError::Protocol(_) => WalletError::ApprovalRefused,
        // Of the scopes this signer knows, only Paykit's selling labels are one app's at a time.
        SignerError::Refused(SignerRefusal::ScopeTaken { scope, app_id }) => {
            match AppScope::from(&scope) {
                AppScope::RequestLabel { label } => crate::error::label_taken(label, app_id),
                _ => WalletError::ApprovalRefused,
            }
        }
        SignerError::Refused(SignerRefusal::ClockOff { .. }) => {
            crate::error::own_failure(crate::error::DEVICE_CLOCK_OFF)
        }
        SignerError::Refused(SignerRefusal::Recovering) => {
            crate::error::own_failure(crate::error::ACCOUNT_START_UNFINISHED)
        }
        SignerError::Refused(
            SignerRefusal::FirstAccountPresent
            | SignerRefusal::FirstEnrollmentHeld
            | SignerRefusal::RecordsBehind { .. },
        ) => WalletError::SignerRestoreRequired,
        SignerError::NotNamed { .. } => WalletError::NotSigner,
        // The first two come for an answer that passes, such as a proxy's `503`, and for one that
        // lasts, and the signer doesn't say which. The last one passes.
        SignerError::Refused(SignerRefusal::KeyRecovery(
            KeyRecoveryStop::NotServing
            | KeyRecoveryStop::DispatchCopy
            | KeyRecoveryStop::SurveyChanged,
        )) => retry_later(NO_USABLE_ANSWER),
        SignerError::Refused(SignerRefusal::FlowInProgress) => {
            retry_later("a step the signer took before isn't finished yet")
        }
        // The service's store differs from the one the pending first creation was made for, so
        // that creation can't go on there (Dispatch account binding 3).
        SignerError::Refused(
            SignerRefusal::AlreadySetUp | SignerRefusal::FirstEnrollmentUnavailable,
        ) => WalletError::EnrollmentConflict,
        // Two of these name a file on the Homeserver that doesn't read, over which nothing is
        // written: it can be another installation's. A set-up meets them only where this device
        // holds no signed copy either, so a restore has nothing to go on from (Dispatch spec
        // 12.8).
        SignerError::Alarm(_)
        | SignerError::HandedOver { .. }
        | SignerError::Refused(
            SignerRefusal::HandingOver { .. }
            | SignerRefusal::TakingOver
            | SignerRefusal::Erased
            | SignerRefusal::ClaimHeld { .. }
            | SignerRefusal::NoBackup
            | SignerRefusal::UnreadableBackup
            | SignerRefusal::HomeserverCopyUnreadable
            | SignerRefusal::StaleBackup
            | SignerRefusal::KeyRecovery(_),
        ) => AppError::Refused(AppRefusal::Stopped).into(),
        SignerError::Refused(_) => WalletError::ApprovalRefused,
        _ => WalletError::ApprovalRefused,
    }
}

/// The protocols this signer knows: Paykit's, and the `swap` protocol beside it, so it can
/// approve and renew a certificate holding `swap` (`specs/swap/spec.md` Section 2, "One
/// certificate"). Knowing a protocol grants nothing: each scope still needs the request and
/// the user's approval.
pub(crate) fn paykit_protocols() -> Result<Protocols, WalletError> {
    Protocols::new(vec![
        Arc::new(paykit_lib::signer::PaykitProtocol),
        Arc::new(swap_protocol::SwapSignerProtocol),
    ])
    .map_err(SignerError::from)
    .map_err(map_signer_error)
}

pub(crate) fn stored_origin(signer: &Signer) -> Result<Option<String>, SignerError> {
    if let Some(doc) = signer.identity_doc()? {
        return Ok(Some(doc.inbox().url.clone()));
    }
    Ok(signer.first_enrollment_origin()?.map(str::to_owned))
}

/// Whether `signer` holds a first set-up that hasn't found an account yet, at another Dispatch
/// than `origin`.
fn stopped_elsewhere(signer: &Signer, origin: &str) -> bool {
    signer.status() == SignerStatus::Enrolling
        && matches!(signer.first_enrollment_origin(), Ok(Some(at)) if at != origin)
}

impl WalletHost {
    /// Wait for the other calls of this host that use the signer's records, which take one
    /// writer: until the answer is dropped, no other one starts. After [`SIGNER_TURN_LIMIT`] it
    /// is refused as a store in use, so a call the host makes from inside another one, or one
    /// behind a slow network, ends too.
    pub(crate) async fn signer_turn(&self) -> Result<OwnedMutexGuard<()>, WalletError> {
        tokio::time::timeout(SIGNER_TURN_LIMIT, self.signer_turn.clone().lock_owned())
            .await
            .map_err(|_| StoreError::InUse.into())
    }

    pub(crate) fn signer_env(
        &self,
        identity: [u8; 32],
        signer_store: &Arc<SignerStore>,
        protocols: Protocols,
    ) -> SignerEnv {
        SignerEnv {
            store: StoreHandle::new(signer_store.clone()),
            clock: self.clock.clone(),
            transport: self.transport.clone(),
            homeserver: Arc::new(SignerHomeserver {
                identity,
                reader: self.home.clone(),
                writer: self.writer.clone(),
            }),
            protocols,
        }
    }
}

#[uniffi::export]
impl WalletHost {
    /// Review and approve this app's own enrollment request using the user's 32-byte Pubky
    /// identity secret key, with Paykit's protocol rules registered (Paykit spec 3.1, 3.2;
    /// Dispatch spec 12.1).
    ///
    /// Use this when the host holds the identity key directly (such as sign-up users in
    /// Bitkit) instead of an external signer like Pubky Ring. The host's `WalletHomeserver`
    /// session for this identity must hold authenticated read/write capabilities covering
    /// `/pub/pubky-dispatch/v1/` and `/priv/pubky-dispatch/v1/signer-backup.json`.
    ///
    /// On first use for this identity, this enrolls the identity at `dispatch_origin` and
    /// publishes its initial `identity.json` and signer backup before approving the app
    /// request. Records of a first use that stopped and no longer read are set up anew, and a
    /// first use that stopped at another Dispatch, such as a wrong address or one that is gone,
    /// goes on at this one. Once the identity is set up, its own Dispatch counts, whichever one
    /// `dispatch_origin` names.
    ///
    /// When this installation holds no signer records for an identity that already has a Dispatch
    /// account, another installation finished the identity's first enrollment before this one,
    /// or its records are behind a newer version it signed itself or no longer read or verify,
    /// this returns `WalletError::SignerRestoreRequired`; call
    /// `WalletHost::restore_own_signer` and then this again, once per attempt. When its
    /// records show that another installation signs, this returns `WalletError::NotSigner`,
    /// after which only the user starts a take-over. What a newer version of the signer wrote
    /// is answered as `WalletError::UpdateRequired`.
    ///
    /// The host gets `WalletError::EnrollmentConflict` if the signer is already set up when this
    /// call tries to create it, or if the pending first enrollment cannot continue because the
    /// Dispatch now uses a different store.
    ///
    /// If another app of this identity holds a requested selling label, the call
    /// returns `WalletError::Permanent` with the code `label_taken`. On that failure,
    /// `taken_label()` returns the label and the App ID of the app that holds it.
    ///
    /// When retrying after a crash or failure, use the same `signed_request` to resume an
    /// unfinished signer step or get the original approval claim again. If the first enrollment
    /// failed or expired and can still go ahead, each call sends it again once and returns the
    /// service's own failure while that lasts. Pass the returned `identity` and `claim` to
    /// `WalletEnrollment::accept_approval`, then call `WalletHost::complete_enrollment`.
    ///
    /// The secret bytes are zeroized as soon as the call finishes and are never stored in
    /// the wallet store or included in errors or logs.
    #[allow(clippy::too_many_arguments)]
    pub async fn approve_own_enrollment(
        &self,
        identity_secret: Vec<u8>,
        dispatch_origin: String,
        signed_request: Vec<u8>,
        client_id: String,
        client_key: Vec<u8>,
        capabilities: String,
        auth_secret: Vec<u8>,
    ) -> Result<SelfEnrollmentApproval, WalletError> {
        let identity_secret = Zeroizing::new(identity_secret);
        let auth_secret = Zeroizing::new(auth_secret);
        let secret = IdentitySecret::from_slice(&identity_secret)
            .map_err(|_| WalletError::invalid("identity secret"))?;
        drop(identity_secret);

        if !is_origin(&dispatch_origin) {
            return Err(WalletError::invalid("dispatch origin"));
        }
        let signed_doc: SignedDoc = serde_json::from_slice(&signed_request)
            .map_err(|_| WalletError::invalid("signed request"))?;
        let auth_secret_bytes: Zeroizing<[u8; 32]> = Zeroizing::new(
            auth_secret
                .as_slice()
                .try_into()
                .map_err(|_| WalletError::invalid("auth secret"))?,
        );
        drop(auth_secret);
        let auth = AuthRequest {
            client_id,
            client_key: fixed(client_key, "auth client key")?,
            caps: capabilities,
            secret: *auth_secret_bytes,
        };
        drop(auth_secret_bytes);

        let verified_request =
            AppRequest::verify(&signed_doc).map_err(|_| WalletError::ApprovalRefused)?;
        if !verified_request.binds(&auth) {
            return Err(WalletError::ApprovalRefused);
        }
        let request_hash = verified_request.hash();

        let protocols = paykit_protocols()?;
        // Check scopes, capability paths, and Paykit protocol rules before opening or
        // creating signer records so a refused request never enrolls an account or publishes
        // identity.json / signer-backup.json (Dispatch wire 3.9 steps 1-3).
        let body = verified_request.body();
        protocols.terms(&body.scopes).map_err(map_signer_error)?;
        let further =
            check_caps(&body.caps, &body.app_id).map_err(|_| WalletError::ApprovalRefused)?;
        // A protocol adds its paths for reading and writing, and its rule judges only those: a
        // path asked for read only is the app's own choice.
        let asked: Vec<&str> = further
            .into_iter()
            .filter_map(|(path, access)| (access == PathAccess::ReadWrite).then_some(path))
            .collect();
        protocols
            .check_grant_paths(&body.app_id, &body.scopes, &asked)
            .map_err(map_signer_error)?;

        let this = self.clone();
        crate::runtime::run(move || async move {
            let _turn = this.signer_turn().await?;
            let vault = Arc::new(EphemeralVault(secret));
            let keyring = IdentityKeyring::open(vault.clone())
                .map_err(SignerError::from)
                .map_err(map_signer_error)?;
            let identity = keyring.public_key();

            let signer_store = SignerStore::new(this.store.clone());
            let env = this.signer_env(identity, &signer_store, protocols);

            let opened = match Signer::open(env.clone(), keyring).await {
                // A first set-up that stopped at another Dispatch, such as one that is gone, goes
                // on at the one the host names now (Dispatch account binding 3).
                Ok(signer) if stopped_elsewhere(&signer, &dispatch_origin) => {
                    let _ = signer.close().await;
                    None
                }
                Ok(signer) => Some(signer),
                // Records of a first set-up that no longer read are set up anew. Where more than
                // that shows, `create` changes nothing.
                Err(
                    SignerError::Refused(SignerRefusal::NotSetUp)
                    | SignerError::StoredData(_)
                    | SignerError::Records(
                        RecordsFault::Undecodable { .. }
                        | RecordsFault::Incomplete
                        | RecordsFault::Damaged(_),
                    ),
                ) => None,
                Err(error) => {
                    signer_store.finish_leases().await?;
                    return Err(map_signer_error(error));
                }
            };
            let mut signer = match opened {
                Some(signer) => signer,
                None => {
                    // Drain any lease the signer above released before acquiring for create.
                    signer_store.finish_leases().await?;
                    let fresh_keyring = IdentityKeyring::open(vault)
                        .map_err(SignerError::from)
                        .map_err(map_signer_error)?;
                    match Signer::create(env, fresh_keyring, &dispatch_origin).await {
                        Ok(signer) => signer,
                        Err(error) => {
                            signer_store.finish_leases().await?;
                            return Err(map_signer_error(error));
                        }
                    }
                }
            };

            let approval_result: Result<_, WalletError> = async {
                signer.resume().await.map_err(map_signer_error)?;
                let approved = match signer.approved(&request_hash).map_err(map_signer_error)? {
                    Some(existing) => existing,
                    None => {
                        let review = signer
                            .review(&signed_doc, &auth)
                            .map_err(map_signer_error)?;
                        signer.approve(review).await.map_err(map_signer_error)?
                    }
                };
                // Of a restore this call finished. Only now: where the approval fails, the
                // restore made again still says it.
                clear_records_replaced(&mut signer).await;
                Ok(approved)
            }
            .await;
            let signer_id = signer.install_id().to_vec();

            let answer = approval_result.map(|approved| SelfEnrollmentApproval {
                identity: identity.into(),
                claim: approved.claim,
                caps: approved.caps,
                signer_id,
            });
            // What an answered call approved stays done whether or not its records close or
            // release in time. A failed call reports that its records are still held.
            let _ = signer.close().await;
            let lease_result = signer_store.finish_leases().await;
            if answer.is_err() {
                lease_result?;
            }
            answer
        })
        .await
    }

    /// Go on as the identity's signer on this installation, while the signer is still the one
    /// this wallet had (Dispatch spec 12.8). It restores from the signer's backup on the
    /// Homeserver, and with the identity key alone where that backup is missing, damaged or
    /// old. Records on this device that no longer read or verify are replaced.
    ///
    /// `signer_id` is the ID the wallet saved last. When another installation signs, this
    /// changes nothing and returns `WalletError::NotSigner`. `WalletHost::take_over_signing` is
    /// the call for a user who wants to sign here all the same, and for a wallet with no saved
    /// ID.
    ///
    /// The wallet calls this by itself, once, whenever a call returned
    /// `WalletError::SignerRestoreRequired`, and then makes that call again. It asks the user
    /// nothing, and shows a failure with a retry. After it this installation signs; one that
    /// signed before stops signing, and its app goes on working. Each restore over records that
    /// are missing, damaged or behind gives a new signer ID. So of two copies of one
    /// installation, such as an old phone beside the one it was copied to, the one restored
    /// last signs, and the other one's call returns `WalletError::NotSigner`.
    ///
    /// After a failure, call this again with the same `signer_id`, or
    /// `WalletHost::approve_own_enrollment`: either finishes a restore that had started, and only
    /// this call's answer says what it cut off or replaced. Either also finishes a take-over the
    /// user had started with `WalletHost::take_over_signing`, which the user asked for then.
    /// Keep the saved ID until a call returns the new one: `WalletHost::resume_app_approvals`
    /// returns it at the next start where this call's answer was lost.
    ///
    /// `WalletError::RetryLater` means that the service or the Homeserver gave no usable answer
    /// for now. The signer doesn't tell a service that fails for now from one that no longer
    /// serves the account, so the code `dispatch_unavailable` can also last.
    /// `WalletError::Recovery` means that trying again doesn't help. The host guide's
    /// "Replacing the signer" says what each answer means.
    ///
    /// The call goes on when the host stops waiting for it. The host's `WalletHomeserver`
    /// session for this identity must hold authenticated read/write capabilities covering
    /// `/pub/pubky-dispatch/v1/` and `/priv/pubky-dispatch/v1/signer-backup.json`. The identity
    /// secret is handled as in `WalletHost::approve_own_enrollment`.
    pub async fn restore_own_signer(
        &self,
        identity_secret: Vec<u8>,
        signer_id: Vec<u8>,
    ) -> Result<LocalSigner, WalletError> {
        let keyring = own_keyring(identity_secret)?;
        let saved = fixed(signer_id, "signer id")?;
        self.sign_here(keyring, Some(saved)).await
    }

    /// Sign for the identity from this installation on, whichever installation signs now,
    /// which can be another app such as Pubky Ring (Dispatch spec 4.3, 12.8).
    ///
    /// Call this only when the user starts it, for example from the status a wallet shows on
    /// `WalletError::NotSigner`; never by itself, or two devices would take the role from each
    /// other in turns. A take-over that stopped part way is finished by the next call, this one
    /// or an automatic one. Otherwise it is as `WalletHost::restore_own_signer`. It returns
    /// `WalletError::NotSigner` only when another installation signs at the same moment and
    /// wins: call it again.
    pub async fn take_over_signing(
        &self,
        identity_secret: Vec<u8>,
    ) -> Result<LocalSigner, WalletError> {
        self.sign_here(own_keyring(identity_secret)?, None).await
    }
}

/// The answer of a restore says that records were replaced, so a later one needn't. An alert
/// that can't be cleared only makes the later one say it again. It never fails the call, whose
/// answer alone names the apps that were disconnected.
pub(crate) async fn clear_records_replaced(signer: &mut Signer) {
    for told in signer.alert_occurrences() {
        if told.alert == Alert::RecordsReplaced {
            let _ = signer.clear_alert(&told).await;
        }
    }
}

impl WalletHost {
    /// Both calls: with the signer ID the wallet saved, only while that installation, or the
    /// one this device's records show, is still the signer.
    async fn sign_here(
        &self,
        keyring: IdentityKeyring,
        saved: Option<[u8; 16]>,
    ) -> Result<LocalSigner, WalletError> {
        let this = self.clone();
        crate::runtime::run(move || async move {
            let _turn = this.signer_turn().await?;
            let store = SignerStore::new(this.store.clone());
            let env = this.signer_env(keyring.public_key(), &store, paykit_protocols()?);
            let started = UserAction::started();
            let restored = match saved {
                Some(saved) => Signer::restore_own(env, keyring, saved, started).await,
                None => Signer::take_over_signing(env, keyring, started).await,
            };
            let answer = match restored {
                Ok(restored) => {
                    let mut signer = restored.signer;
                    clear_records_replaced(&mut signer).await;
                    let signer_id = signer.install_id().into();
                    // The signer is restored whether or not its records close in time.
                    let _ = signer.close().await;
                    Ok(LocalSigner {
                        signer_id,
                        cut_off: restored.cut_off.into_iter().map(Vec::from).collect(),
                        records_replaced: restored.records_replaced,
                    })
                }
                Err(error) => Err(map_restore_error(error)),
            };
            let released = store.finish_leases().await;
            if answer.is_err() {
                released?;
            }
            answer
        })
        .await
    }
}
