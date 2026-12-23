//! Self-enrollment approval for apps that hold the user's Pubky identity key
//! (Paykit spec 3.1, 3.2; Dispatch spec 12.1).

use crate::{fixed, runtime::SIGNER_TURN_LIMIT, SignerStore, WalletError, WalletHost};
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
    AddOutcome, Homeserver, IdentityKeyring, IdentitySecret, KeyError, KeyRecoveryStop, Protocols,
    Refusal as SignerRefusal, SecretVault, Signer, SignerEnv, SignerError, SignerStatus,
    UserConfirmed, VaultError,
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

/// The keyring of a 32-byte identity secret given for one call, whose bytes are zeroized.
pub(crate) fn own_keyring(identity_secret: Vec<u8>) -> Result<IdentityKeyring, WalletError> {
    let identity_secret = Zeroizing::new(identity_secret);
    let secret = IdentitySecret::from_slice(&identity_secret)
        .map_err(|_| WalletError::invalid("identity secret"))?;
    IdentityKeyring::open(Arc::new(EphemeralVault(secret)))
        .map_err(SignerError::from)
        .map_err(map_signer_error)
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
        Box::pin(async move { self.reader.get(self.identity, path).await })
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

/// A failure of the signer that a later call may pass.
fn retry_later(reason: &str) -> WalletError {
    PaykitError::from(paykit_sdk::Refusal::DispatchUnavailable(reason.into())).into()
}

/// The failure of a survey, which only reads: an answer the service didn't sign, such as a
/// proxy's `503`, leaves nothing behind that another call could repeat, unlike one to a
/// request that changes something (Dispatch wire 7.1).
fn map_survey_error(error: SignerError) -> WalletError {
    match error {
        SignerError::Dispatch(ClientError::BadServiceSignature { .. }) => {
            retry_later("no usable answer about the account came from the service")
        }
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
        SignerError::Records(_) | SignerError::StoredData(_) => StoreError::Corrupt.into(),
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
        SignerError::Refused(SignerRefusal::ClockOff { .. }) => {
            AppError::Refused(AppRefusal::NotNow("device clock off dispatch time".into())).into()
        }
        SignerError::Refused(
            SignerRefusal::FirstAccountPresent
            | SignerRefusal::FirstEnrollmentHeld
            | SignerRefusal::RecordsBehind { .. },
        ) => WalletError::SignerRestoreRequired,
        SignerError::NotNamed { .. } => WalletError::NotSigner,
        // The survey gives each of these for an answer that passes, such as a proxy's `503`,
        // and for one that lasts, and doesn't say which.
        SignerError::Refused(SignerRefusal::KeyRecovery(
            KeyRecoveryStop::NotServing | KeyRecoveryStop::DispatchCopy,
        )) => retry_later("no usable answer about the account came from the service"),
        SignerError::Refused(SignerRefusal::FlowInProgress) => {
            retry_later("a step the signer took before isn't finished yet")
        }
        // The service's store differs from the one the pending first creation was made for, so
        // that creation can't go on there (Dispatch account binding 3).
        SignerError::Refused(
            SignerRefusal::AlreadySetUp | SignerRefusal::FirstEnrollmentUnavailable,
        ) => WalletError::EnrollmentConflict,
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
    /// request. When this installation holds no signer records for an identity that already
    /// has a Dispatch account, another installation finished the identity's first enrollment
    /// before this one, or its records are behind a newer version it signed itself, this
    /// returns `WalletError::SignerRestoreRequired`; call
    /// `WalletHost::restore_own_signer` and then this again, once per attempt. When its
    /// records show that another installation signs, this returns `WalletError::NotSigner`,
    /// after which only the user starts a take-over. Passing a different `dispatch_origin` than
    /// the identity's stored origin returns `WalletError::EnrollmentConflict`. Repeating the
    /// call with the same `signed_request` and `dispatch_origin` after a crash or any failure
    /// resumes any unfinished signer step and returns the original approval claim
    /// idempotently. A first enrollment that failed or expired goes on this way too: each call
    /// sends it again once, and returns the service's own failure while that lasts. Pass the
    /// returned `identity` and `claim` to `WalletEnrollment::accept_approval`, then call
    /// `WalletHost::complete_enrollment`.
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
        let grant_paths = protocols
            .grant_paths(&body.app_id, &body.scopes)
            .map_err(map_signer_error)?;
        let further =
            check_caps(&body.caps, &body.app_id).map_err(|_| WalletError::ApprovalRefused)?;
        // No one reviews this request's paths, so it names none but the protocols' own.
        let added = |path: &str, access| {
            access == PathAccess::ReadWrite && grant_paths.iter().any(|p| p.path == path)
        };
        if !further.iter().all(|(path, access)| added(path, *access)) {
            return Err(WalletError::ApprovalRefused);
        }
        let asked: Vec<&str> = body
            .caps
            .split(',')
            .filter_map(|cap| cap.strip_suffix(":rw"))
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

            let mut signer = match Signer::open(env.clone(), keyring).await {
                Ok(signer) => signer,
                Err(SignerError::Refused(SignerRefusal::NotSetUp)) => {
                    // Drain any lease released by the failed open before acquiring for create.
                    let _ = signer_store.finish_leases().await;
                    let fresh_keyring = IdentityKeyring::open(vault)
                        .map_err(SignerError::from)
                        .map_err(map_signer_error)?;
                    match Signer::create(env, fresh_keyring, &dispatch_origin).await {
                        Ok(signer) => signer,
                        Err(error) => {
                            let _ = signer_store.finish_leases().await;
                            return Err(map_signer_error(error));
                        }
                    }
                }
                Err(error) => {
                    let _ = signer_store.finish_leases().await;
                    return Err(map_signer_error(error));
                }
            };

            let approval_result: Result<_, WalletError> = async {
                if let Some(existing_origin) = stored_origin(&signer).map_err(map_signer_error)? {
                    if existing_origin != dispatch_origin {
                        return Err(WalletError::EnrollmentConflict);
                    }
                }
                signer.resume().await.map_err(map_signer_error)?;
                if let Some(existing_origin) = stored_origin(&signer).map_err(map_signer_error)? {
                    if existing_origin != dispatch_origin {
                        return Err(WalletError::EnrollmentConflict);
                    }
                }
                if let Some(existing) = signer.approved(&request_hash).map_err(map_signer_error)? {
                    return Ok(existing);
                }
                let review = signer
                    .review(&signed_doc, &auth)
                    .map_err(map_signer_error)?;
                signer.approve(review).await.map_err(map_signer_error)
            }
            .await;
            let signer_id = signer.install_id().to_vec();

            let close_result = signer.close().await;
            let lease_result = signer_store.finish_leases().await;

            let approved = approval_result?;
            close_result.map_err(map_signer_error)?;
            lease_result?;

            Ok(SelfEnrollmentApproval {
                identity: identity.into(),
                claim: approved.claim,
                caps: approved.caps,
                signer_id,
            })
        })
        .await
    }

    /// Restore this device's local signer state for the identity from its Homeserver backup
    /// (`/priv/pubky-dispatch/v1/signer-backup.json`) and sign from this installation on,
    /// while the identity's signer is still the one this wallet had (Dispatch spec 12.8).
    /// Returns this installation's signer ID, as `SelfEnrollmentApproval::signer_id`.
    ///
    /// `signer_id` is the ID the wallet saved last. When the `identity.json` the Dispatch
    /// holds names neither it nor this installation, another one signs: this changes nothing
    /// and returns `WalletError::NotSigner`. `WalletHost::take_over_signing` is the call for
    /// a user who wants to sign here all the same, and for a wallet with no saved ID.
    ///
    /// Call this after `WalletHost::approve_own_enrollment` returns
    /// `WalletError::SignerRestoreRequired` (for example after a reinstall or a restore from
    /// a wallet backup), then call that again. The user's own action is the confirmation
    /// Dispatch spec 12.8 asks for: restoring the wallet, or setting up or signing in to their
    /// profile on this device. Show no extra question, and show a failed restore as a failure
    /// with a retry. After the restore this installation signs; one that signed before stops
    /// signing, and its app goes on working.
    ///
    /// After a failure, call this again with the same `signer_id`, or
    /// `WalletHost::approve_own_enrollment`: either finishes a restore that had started. Either
    /// also finishes a take-over the user had started with `WalletHost::take_over_signing`,
    /// which the user asked for then. Keep the saved ID until a call returns the new one.
    ///
    /// `WalletError::RetryLater` with code `dispatch_unavailable` means that the service gave
    /// no usable answer about the account, or that an earlier step of the signer isn't
    /// finished. The signer doesn't tell a service that fails for now from one that no longer
    /// serves the account, so this code can also last.
    ///
    /// Known limit: the signer is read from the version the Dispatch serves. While that is
    /// older than the signer backup, as after the service lost data, an installation that took
    /// over since isn't noticed.
    ///
    /// The host's `WalletHomeserver` session for this identity must hold authenticated
    /// read/write capabilities covering `/pub/pubky-dispatch/v1/` and
    /// `/priv/pubky-dispatch/v1/signer-backup.json`. The secret bytes are zeroized as soon as
    /// the call finishes and are never stored in the wallet store or included in errors or
    /// logs.
    pub async fn restore_own_signer(
        &self,
        identity_secret: Vec<u8>,
        signer_id: Vec<u8>,
    ) -> Result<Vec<u8>, WalletError> {
        let identity_secret = Zeroizing::new(identity_secret);
        let saved = fixed(signer_id, "signer id")?;
        self.restore_signer(identity_secret, Some(saved)).await
    }

    /// Sign for the identity from this installation on, whichever installation signs now,
    /// which can be another app such as Pubky Ring (Dispatch spec 4.3, 12.8). Returns this
    /// installation's signer ID, as `SelfEnrollmentApproval::signer_id`.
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
    ) -> Result<Vec<u8>, WalletError> {
        self.restore_signer(Zeroizing::new(identity_secret), None)
            .await
    }
}

impl WalletHost {
    /// Restore the signer from its backup, on an empty store or in place, and return this
    /// installation's signer ID. With `saved`, only while the Dispatch's `identity.json` names
    /// that installation or this one. That is read before the restore, so an installation that
    /// takes over between the two isn't noticed. In place, an unfinished step goes first, and
    /// where this installation then signs, nothing is restored.
    async fn restore_signer(
        &self,
        identity_secret: Zeroizing<Vec<u8>>,
        saved: Option<[u8; 16]>,
    ) -> Result<Vec<u8>, WalletError> {
        let secret = IdentitySecret::from_slice(&identity_secret)
            .map_err(|_| WalletError::invalid("identity secret"))?;
        drop(identity_secret);

        let protocols = paykit_protocols()?;
        let this = self.clone();
        crate::runtime::run(move || async move {
            let _turn = this.signer_turn().await?;
            let vault = Arc::new(EphemeralVault(secret));
            let open_keyring = || {
                IdentityKeyring::open(vault.clone())
                    .map_err(SignerError::from)
                    .map_err(map_signer_error)
            };
            let keyring = open_keyring()?;
            let identity = keyring.public_key();

            let signer_store = SignerStore::new(this.store.clone());
            let env = this.signer_env(identity, &signer_store, protocols);

            let (mut signer, restore_in_place) = match Signer::open(env.clone(), keyring).await {
                Ok(signer) => (signer, true),
                Err(SignerError::Refused(SignerRefusal::NotSetUp)) => {
                    let _ = signer_store.finish_leases().await;
                    if let Some(saved) = saved {
                        let survey =
                            Signer::survey_key_recovery_new(env.clone(), open_keyring()?).await;
                        let _ = signer_store.finish_leases().await;
                        if survey.map_err(map_survey_error)?.signer != saved {
                            return Err(WalletError::NotSigner);
                        }
                    }
                    match Signer::restore_new(
                        env,
                        open_keyring()?,
                        UserConfirmed::shown_and_confirmed(),
                    )
                    .await
                    {
                        Ok(signer) => (signer, false),
                        Err(error) => {
                            let _ = signer_store.finish_leases().await;
                            return Err(map_signer_error(error));
                        }
                    }
                }
                Err(error) => {
                    let _ = signer_store.finish_leases().await;
                    return Err(map_signer_error(error));
                }
            };

            let restore_result = async {
                if restore_in_place {
                    // What this installation signed before is finished first, such as a restore
                    // that stopped before its delivery or its backup. That takes the role from
                    // no installation that signed since: the Dispatch takes a version only on
                    // the one it was built on. A first enrollment is the approval's to finish.
                    let enrolled = signer.identity_doc().map_err(map_signer_error)?.is_some();
                    let resumed = if enrolled {
                        signer.resume().await
                    } else {
                        Ok(())
                    };
                    let own = signer.install_id();
                    match signer.survey_key_recovery().await {
                        Ok(survey) if survey.signer == own => {
                            let newest = signer.identity_doc().map_err(map_signer_error)?;
                            // The records can still be behind, or name another installation.
                            if signer.status() == SignerStatus::Signing
                                && newest.is_some_and(|doc| doc.version() == survey.version)
                            {
                                // This installation signs: nothing is left to restore.
                                return resumed.map_err(map_signer_error);
                            }
                        }
                        Ok(survey) if saved.is_some_and(|saved| survey.signer != saved) => {
                            return Err(WalletError::NotSigner);
                        }
                        Ok(_) => {}
                        // The step is still unfinished, for the reason `resume` gave.
                        Err(error @ SignerError::Refused(SignerRefusal::FlowInProgress)) => {
                            return Err(map_signer_error(resumed.err().unwrap_or(error)));
                        }
                        Err(error) if saved.is_some() => return Err(map_survey_error(error)),
                        // The restore judges the copies itself, and takes some the survey
                        // refuses.
                        Err(_) => {}
                    }
                    signer
                        .restore(UserConfirmed::shown_and_confirmed())
                        .await
                        .map_err(map_signer_error)?;
                }
                signer.resume().await.map_err(map_signer_error)
            }
            .await;
            let signer_id = signer.install_id().to_vec();

            let close_result = signer.close().await;
            let lease_result = signer_store.finish_leases().await;

            restore_result?;
            close_result.map_err(map_signer_error)?;
            lease_result?;
            Ok(signer_id)
        })
        .await
    }
}
