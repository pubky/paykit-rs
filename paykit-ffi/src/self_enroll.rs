//! Self-enrollment approval for apps that hold the user's Pubky identity key
//! (Paykit spec 3.1, 3.2; Dispatch spec 12.1).

use crate::{fixed, SignerStore, WalletError, WalletHost};
use paykit_sdk::PaykitError;
use pubky_dispatch_client::{
    app::{AppError, HomeserverReader, HomeserverWriter, Refusal as AppRefusal},
    error::StoreError,
    store::StoreHandle,
    transport::{BoxFuture, TransportError},
};
use pubky_dispatch_core::{
    records::{is_origin, AppRequest, AuthRequest},
    sig::SignedDoc,
};
use pubky_dispatch_signer::{
    AddOutcome, Homeserver, IdentityKeyring, IdentitySecret, KeyError, Protocols,
    Refusal as SignerRefusal, SecretVault, Signer, SignerEnv, SignerError, VaultError,
};
use std::{fmt, sync::Arc};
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

fn map_signer_error(error: SignerError) -> WalletError {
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
            SignerRefusal::AlreadySetUp
            | SignerRefusal::FirstAccountPresent
            | SignerRefusal::FirstEnrollmentHeld,
        )
        | SignerError::NotNamed { .. } => WalletError::EnrollmentConflict,
        SignerError::Alarm(_)
        | SignerError::HandedOver { .. }
        | SignerError::Refused(
            SignerRefusal::RecordsBehind { .. }
            | SignerRefusal::HandingOver { .. }
            | SignerRefusal::TakingOver
            | SignerRefusal::Erased
            | SignerRefusal::ClaimHeld { .. },
        ) => AppError::Refused(AppRefusal::Stopped).into(),
        SignerError::Refused(_) => WalletError::ApprovalRefused,
        _ => WalletError::ApprovalRefused,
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
    /// session for this identity must hold read/write capabilities covering
    /// `/pub/pubky-dispatch/v1/` and `/priv/pubky-dispatch/v1/signer-backup.json`.
    ///
    /// On first use for this identity, this enrolls the identity at `dispatch_origin` and
    /// publishes its initial `identity.json` and signer backup before approving the app
    /// request. Repeating the call with the same `signed_request` after a crash or retry
    /// resumes any unfinished signer step and returns the original approval claim
    /// idempotently. Pass the returned `identity` and `claim` to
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

        let this = self.clone();
        crate::runtime::run(async move {
            let vault = Arc::new(EphemeralVault(secret));
            let keyring = IdentityKeyring::open(vault.clone())
                .map_err(SignerError::from)
                .map_err(map_signer_error)?;
            let identity = keyring.public_key();

            let protocols = Protocols::new(vec![Arc::new(paykit_lib::signer::PaykitProtocol)])
                .map_err(SignerError::from)
                .map_err(map_signer_error)?;
            let signer_store = SignerStore::new(this.store.clone());
            let env = SignerEnv {
                store: StoreHandle::new(signer_store.clone()),
                clock: this.clock.clone(),
                transport: this.transport.clone(),
                homeserver: Arc::new(SignerHomeserver {
                    identity,
                    reader: this.home.clone(),
                    writer: this.writer.clone(),
                }),
                protocols,
            };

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

            let approval_result = async {
                signer.resume().await?;
                if let Some(existing) = signer.approved(&request_hash)? {
                    return Ok::<_, SignerError>(existing);
                }
                let review = signer.review(&signed_doc, &auth)?;
                signer.approve(review).await
            }
            .await;

            let close_result = signer.close().await;
            let lease_result = signer_store.finish_leases().await;

            let approved = approval_result.map_err(map_signer_error)?;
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
}
