//! Self-enrollment approval for apps that hold the user's Pubky identity key
//! (Paykit spec 3.1, 3.2; Dispatch spec 12.1).

use crate::{fixed, runtime::SIGNER_TURN_LIMIT, SignerStore, WalletError, WalletHost};
use paykit_sdk::PaykitError;
use pubky_dispatch_client::{
    app::{AppError, HomeserverReader, HomeserverWriter, Refusal as AppRefusal},
    error::StoreError,
    store::StoreHandle,
    transport::{BoxFuture, TransportError},
};
use pubky_dispatch_core::{
    records::{check_caps, is_origin, AppRequest, AuthRequest},
    sig::SignedDoc,
};
use pubky_dispatch_signer::{
    AddOutcome, Homeserver, IdentityKeyring, IdentitySecret, KeyError, Protocols,
    Refusal as SignerRefusal, SecretVault, Signer, SignerEnv, SignerError, UserConfirmed,
    VaultError,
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
}

impl fmt::Debug for SelfEnrollmentApproval {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SelfEnrollmentApproval")
            .field("identity_bytes", &self.identity.len())
            .field("claim_bytes", &self.claim.len())
            .field("caps", &self.caps)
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
            SignerRefusal::FirstAccountPresent | SignerRefusal::RecordsBehind { .. },
        )
        | SignerError::NotNamed { .. } => WalletError::SignerRestoreRequired,
        SignerError::Refused(SignerRefusal::AlreadySetUp | SignerRefusal::FirstEnrollmentHeld) => {
            WalletError::EnrollmentConflict
        }
        SignerError::Alarm(_)
        | SignerError::HandedOver { .. }
        | SignerError::Refused(
            SignerRefusal::HandingOver { .. }
            | SignerRefusal::TakingOver
            | SignerRefusal::Erased
            | SignerRefusal::ClaimHeld { .. }
            | SignerRefusal::NoBackup
            | SignerRefusal::UnreadableBackup
            | SignerRefusal::StaleBackup,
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
    /// request. If the identity already has a Dispatch account or another active signer
    /// installation, this returns `WalletError::SignerRestoreRequired`; obtain user
    /// confirmation and call `WalletHost::restore_own_signer` before retrying. Passing a
    /// different `dispatch_origin` than the identity's stored origin returns
    /// `WalletError::EnrollmentConflict`. Repeating the call with the same `signed_request`
    /// and `dispatch_origin` after a crash or retry resumes any unfinished signer step and
    /// returns the original approval claim idempotently. Pass the returned `identity` and
    /// `claim` to `WalletEnrollment::accept_approval`, then call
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
        let extra: Vec<&str> = grant_paths.iter().map(|p| p.path.as_str()).collect();
        check_caps(&body.caps, &body.app_id, &extra).map_err(|_| WalletError::ApprovalRefused)?;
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

            let close_result = signer.close().await;
            let lease_result = signer_store.finish_leases().await;

            let approved = approval_result?;
            close_result.map_err(map_signer_error)?;
            lease_result?;

            Ok(SelfEnrollmentApproval {
                identity: identity.into(),
                claim: approved.claim,
                caps: approved.caps,
            })
        })
        .await
    }

    /// Restore this device's local signer state for the identity from its Homeserver backup
    /// (`/priv/pubky-dispatch/v1/signer-backup.json`) after obtaining user confirmation to
    /// take over signing on this device (Dispatch spec 12.8).
    ///
    /// Call this after `WalletHost::approve_own_enrollment` returns
    /// `WalletError::SignerRestoreRequired` (for example after a reinstall, restore from
    /// seed, on a second device, or when another signer such as Pubky Ring previously
    /// enrolled the identity), or proactively on a fresh store for an identity that already
    /// has a Dispatch account. Only call this after confirming with the user that this device
    /// should take over signing from any previous signer installation.
    ///
    /// The host's `WalletHomeserver` session for this identity must hold authenticated
    /// read/write capabilities covering `/pub/pubky-dispatch/v1/` and
    /// `/priv/pubky-dispatch/v1/signer-backup.json`. The secret bytes are zeroized as soon as
    /// the call finishes and are never stored in the wallet store or included in errors or
    /// logs.
    pub async fn restore_own_signer(&self, identity_secret: Vec<u8>) -> Result<(), WalletError> {
        let identity_secret = Zeroizing::new(identity_secret);
        let secret = IdentitySecret::from_slice(&identity_secret)
            .map_err(|_| WalletError::invalid("identity secret"))?;
        drop(identity_secret);

        let protocols = paykit_protocols()?;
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

            let (mut signer, restore_in_place) = match Signer::open(env.clone(), keyring).await {
                Ok(signer) => (signer, true),
                Err(SignerError::Refused(SignerRefusal::NotSetUp)) => {
                    let _ = signer_store.finish_leases().await;
                    let fresh_keyring = IdentityKeyring::open(vault)
                        .map_err(SignerError::from)
                        .map_err(map_signer_error)?;
                    match Signer::restore_new(
                        env,
                        fresh_keyring,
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
                    match signer.restore(UserConfirmed::shown_and_confirmed()).await {
                        Ok(_) => {}
                        Err(SignerError::Refused(SignerRefusal::FlowInProgress))
                            if signer.identity_doc()?.is_some() => {}
                        Err(error) => return Err(error),
                    }
                }
                signer.resume().await
            }
            .await;

            let close_result = signer.close().await;
            let lease_result = signer_store.finish_leases().await;

            restore_result.map_err(map_signer_error)?;
            close_result.map_err(map_signer_error)?;
            lease_result?;
            Ok(())
        })
        .await
    }
}
