//! An app's enrollment: its keys and its signed request, the approval the user's signer gives
//! for it, and the join (Paykit spec 3.1, 3.2, Dispatch wire 3.9, 3.10).
//!
//! An [`Enrollment`] goes from pending to approved to joined. Each state is in the host's store
//! before the step that relies on it, so a page that closes at any point goes on from there
//! with the same reference: the keys before the App ID leaves, the signed request before it is
//! shown, the approval before the join. The join itself is found again by loading the app.
//!
//! The host passes the identity it verified at sign-in and the claim the signer returned. The
//! identity's own keys stay with the signer, and nothing here takes them.

use std::sync::Arc;

use paykit_lib::scopes::{check_own_certificate, holds_paykit_scope, is_paykit_root};
use paykit_sdk::{
    AppScopes, JoinRequest, Paykit, PaykitConfig, PaykitError, PaykitProtocol, Rail,
    RequestedScopes, Timer,
};
use pubky_dispatch_client::app::{AppEnv, AppError, Protocol, Refusal};
use pubky_dispatch_client::error::StoreError;
use pubky_dispatch_client::store::{OwnedStoreHandle, StateStore, StoreHandle, WriteBatch};
use pubky_dispatch_core::enc::{self, serde_b64, serde_b64_vec};
use pubky_dispatch_core::keys::AppKeys;
use pubky_dispatch_core::records::{
    check_caps, AppCert, AppRequest, AppRequestBody, Approval, ApprovalClaim, AuthRequest,
};
use pubky_dispatch_core::sig::SignedDoc;
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, Zeroizing};

use crate::error::WalletError;

/// The record's key in its enrollment's namespace.
const RECORD_KEY: &[u8] = b"enrollment";

/// What a page needs to open the user's sign-in request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnrollmentInfo {
    /// The Dispatch App ID.
    pub app_id: [u8; 16],
    /// The Homeserver capabilities the app asks for with its scopes, joined by `,`: its record
    /// and the folder of each of its roles, each `path:rw` (Paykit spec 3.4). The sign-in link
    /// carries them, with any further path the app needs after them.
    pub capabilities: String,
}

/// The signed app request to deliver with the sign-in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnrollmentRequest {
    /// The Dispatch App ID.
    pub app_id: [u8; 16],
    /// The hash of the signed request, which the approval names (Dispatch wire 3.10).
    pub request_hash: [u8; 32],
    /// The signed app request as JSON.
    pub signed_request: Vec<u8>,
}

/// The app request, with the secret of the sign-in it is bound to, which is wiped on drop.
#[derive(Serialize, Deserialize)]
struct PendingRequest {
    signed: SignedDoc,
    #[serde(with = "serde_b64")]
    secret: [u8; 32],
}

impl Drop for PendingRequest {
    fn drop(&mut self) {
        self.secret.zeroize();
    }
}

/// Where an enrollment is. It holds the app's keys, so it has no `Debug`.
#[derive(Serialize, Deserialize)]
enum State {
    Pending {
        keys: AppKeys,
        request: Option<PendingRequest>,
    },
    Approved {
        keys: AppKeys,
        request: PendingRequest,
        #[serde(with = "serde_b64")]
        identity: [u8; 32],
        #[serde(with = "serde_b64_vec")]
        claim: Vec<u8>,
    },
    Joined {
        #[serde(with = "serde_b64")]
        app_id: [u8; 16],
        #[serde(with = "serde_b64")]
        identity: [u8; 32],
        #[serde(with = "serde_b64")]
        claim_hash: [u8; 32],
    },
}

impl State {
    fn app_id(&self) -> [u8; 16] {
        match self {
            Self::Pending { keys, .. } | Self::Approved { keys, .. } => keys.app_id_bytes(),
            Self::Joined { app_id, .. } => *app_id,
        }
    }

    async fn read(store: &OwnedStoreHandle) -> Result<Option<Self>, WalletError> {
        // It holds the keys and the secret as text.
        let Some(record) = store.get(RECORD_KEY).await?.map(Zeroizing::new) else {
            return Ok(None);
        };
        Ok(Some(
            serde_json::from_slice(&record).map_err(|_| StoreError::Corrupt)?,
        ))
    }

    /// The most bytes the record takes: its texts of any length, and room for the member names
    /// and the keys, secret, IDs and hashes of fixed length.
    fn max_record_len(&self) -> usize {
        let (request, claim) = match self {
            Self::Pending { request, .. } => (request.as_ref(), &[][..]),
            Self::Approved { request, claim, .. } => (Some(request), &claim[..]),
            Self::Joined { .. } => (None, &[][..]),
        };
        let signed = request.map_or(0, |r| r.signed.body.len() + r.signed.sig.len());
        512 + signed + claim.len().div_ceil(3) * 4
    }

    async fn save(&self, store: &mut OwnedStoreHandle) -> Result<(), WalletError> {
        // A buffer that grows leaves copies of the keys behind, so it has its full size from the
        // start. The batch and the store own it from `put` on: this copy isn't wiped here.
        let mut record = Vec::with_capacity(self.max_record_len());
        serde_json::to_writer(&mut record, self).map_err(|_| StoreError::Corrupt)?;
        let mut batch = WriteBatch::new();
        batch
            .put(store.namespace(), RECORD_KEY, record)
            .map_err(StoreError::from)?;
        Ok(store.commit(batch).await?)
    }
}

/// What a verified approval gives the join.
struct Approved {
    request: AppRequest,
    /// The approval's JSON, out of the signed claim.
    approval: Vec<u8>,
    /// The hash of the certificate it carries.
    certificate: [u8; 32],
}

impl PendingRequest {
    /// The stored request of the app with `keys`.
    fn app_request(&self, keys: &AppKeys) -> Result<AppRequest, WalletError> {
        let request = AppRequest::verify(&self.signed).map_err(|_| StoreError::Corrupt)?;
        if request.body().app_id != keys.app_id_bytes() {
            return Err(StoreError::Corrupt.into());
        }
        Ok(request)
    }

    /// Check that `claim` is signed by `identity` for this request's sign-in, and that the
    /// approval in it approves this request with a certificate this app can run with (Dispatch
    /// wire 3.10, Paykit spec 3.2).
    fn verify_approval(
        &self,
        keys: &AppKeys,
        identity: &[u8; 32],
        claim: &[u8],
    ) -> Result<Approved, WalletError> {
        let request = self.app_request(keys)?;
        let body = request.body();
        let auth = AuthRequest {
            client_id: body.client_id.clone(),
            client_key: body.client_key,
            caps: body.caps.clone(),
            secret: self.secret,
        };
        let refused = |_| WalletError::ApprovalRefused;
        let claim = ApprovalClaim::from_plaintext(claim).map_err(refused)?;
        let approval = claim.verify(identity, &auth).map_err(refused)?.to_vec();
        let protocol = PaykitProtocol::new();
        let read = Approval::read(
            &approval,
            &request,
            identity,
            &Zeroizing::new(keys.bundle_secret()),
            &|scope| protocol.has_keys(scope),
        )
        .map_err(refused)?;
        if !runs_with(&read.cert) {
            return Err(WalletError::ApprovalRefused);
        }
        Ok(Approved {
            certificate: read.cert.hash(),
            request,
            approval,
        })
    }
}

/// Whether this app can run with `cert`: it passes Paykit's check of an own certificate, which
/// takes more or fewer of Paykit's scopes than the request asked for (Paykit spec 3.2), holds at
/// least one of them (Paykit spec 3.3), and none of a protocol this app doesn't run.
fn runs_with(cert: &AppCert) -> bool {
    let scopes = cert.scopes();
    let is_paykits = |scope: &String| is_paykit_root(scope.split(':').next().unwrap_or_default());
    check_own_certificate(cert).is_ok()
        && holds_paykit_scope(scopes)
        && scopes.iter().all(is_paykits)
}

/// The scopes and permissions of `scopes`, which must name at least one.
fn requested(scopes: AppScopes) -> Result<RequestedScopes, WalletError> {
    match scopes.build() {
        Ok(requested) if !requested.scopes.is_empty() => Ok(requested),
        _ => Err(WalletError::InvalidInput { field: "scopes" }),
    }
}

/// The enrollments in the host's store, each under a reference of the host's.
///
/// The store must be durable and keep every other owner out of a namespace, other tabs and
/// workers included. Each call holds its enrollment's namespace to its end, so a second call
/// with the same reference meanwhile is [`WalletError::Storage`] with
/// [`StorageError::InUse`](crate::error::StorageError::InUse).
pub struct Enrollment {
    store: StoreHandle,
}

impl Enrollment {
    /// The enrollments kept in `store`, which is called on the calling task.
    pub fn new(store: Arc<dyn StateStore>) -> Self {
        Self {
            store: StoreHandle::inline(store),
        }
    }

    async fn open(&self, reference: [u8; 16]) -> Result<OwnedStoreHandle, WalletError> {
        let namespace = format!("paykit-enrollment/{}", enc::b64(&reference));
        Ok(self.store.acquire(&namespace).await?)
    }

    /// Make the app's keys, or find those of an enrollment already begun. `reference` is 16
    /// random bytes the host stores before this call; repeating it after a restart gives the same
    /// app. Pass the scopes [`Enrollment::prepare`] gets: the capabilities follow from them.
    ///
    /// # Errors
    ///
    /// [`WalletError::InvalidInput`] for `scopes`, [`WalletError::RandomUnavailable`] and
    /// [`WalletError::Storage`].
    pub async fn begin(
        &self,
        reference: [u8; 16],
        scopes: AppScopes,
    ) -> Result<EnrollmentInfo, WalletError> {
        let requested = requested(scopes)?;
        let mut store = self.open(reference).await?;
        let state = match State::read(&store).await? {
            Some(state) => state,
            None => {
                let state = State::Pending {
                    keys: AppKeys::generate().map_err(|_| WalletError::RandomUnavailable)?,
                    request: None,
                };
                state.save(&mut store).await?;
                state
            }
        };
        let app_id = state.app_id();
        Ok(EnrollmentInfo {
            app_id,
            capabilities: requested.capabilities(&app_id),
        })
    }

    /// Sign the request for `scopes`, bound to the sign-in `auth` (Paykit spec 3.1, 3.2,
    /// Dispatch wire 3.9). Repeating it with the same scopes and sign-in gives the same signed
    /// request, also once approved.
    ///
    /// `auth.caps` holds [`EnrollmentInfo::capabilities`] and every further file or folder of
    /// the user's Homeserver the app needs, as `path:rw` or `path:r`, joined by `,`. The user
    /// approves them with the app (Dispatch spec 3.4).
    ///
    /// # Errors
    ///
    /// - [`WalletError::InvalidInput`] for `scopes`; for `capabilities` that lack one of
    ///   [`EnrollmentInfo::capabilities`] or break a rule of Dispatch wire 3.9 step 3; or for
    ///   another value of `auth` the request can't carry, as `authRequest`.
    /// - [`WalletError::EnrollmentConflict`] when the reference has a request for another
    ///   sign-in or other scopes.
    /// - [`WalletError::EnrollmentUnavailable`] before [`Enrollment::begin`] and after the join.
    /// - [`WalletError::Storage`].
    pub async fn prepare(
        &self,
        reference: [u8; 16],
        auth: AuthRequest,
        scopes: AppScopes,
    ) -> Result<EnrollmentRequest, WalletError> {
        let requested = requested(scopes)?;
        let mut store = self.open(reference).await?;
        let (keys, prior) = match State::read(&store).await? {
            Some(State::Pending { keys, request }) => (keys, request),
            Some(State::Approved { keys, request, .. }) => (keys, Some(request)),
            Some(State::Joined { .. }) | None => return Err(WalletError::EnrollmentUnavailable),
        };
        let app_id = keys.app_id_bytes();
        let request = match prior {
            Some(prior) => {
                let request = prior.app_request(&keys)?;
                let signed = &request.body().scopes;
                let same_scopes = signed.len() == requested.scopes.len()
                    && requested.scopes.iter().all(|scope| signed.contains(scope));
                // The request binds the secret by its hash.
                if !request.binds(&auth) || !same_scopes {
                    return Err(WalletError::EnrollmentConflict);
                }
                request
            }
            None => {
                let needed = requested.capabilities(&app_id);
                let asks = |cap| auth.caps.split(',').any(|asked| asked == cap);
                if check_caps(&auth.caps, &app_id).is_err() || !needed.split(',').all(asks) {
                    return Err(WalletError::InvalidInput {
                        field: "capabilities",
                    });
                }
                let body = AppRequestBody::new(&keys, requested.scopes, &auth);
                let request =
                    AppRequest::sign(&keys, body).map_err(|_| WalletError::InvalidInput {
                        field: "authRequest",
                    })?;
                let state = State::Pending {
                    keys,
                    request: Some(PendingRequest {
                        signed: request.signed().clone(),
                        secret: auth.secret,
                    }),
                };
                state.save(&mut store).await?;
                request
            }
        };
        Ok(EnrollmentRequest {
            app_id,
            request_hash: request.hash(),
            signed_request: serde_json::to_vec(request.signed())
                .map_err(|_| StoreError::Corrupt)?,
        })
    }

    /// Verify and keep the approval: `identity` is the key the host verified at the sign-in, and
    /// `claim` the claim's decrypted bytes as the signer sent them (Dispatch wire 3.10).
    /// Repeating it with the same two is fine, also after the join.
    ///
    /// # Errors
    ///
    /// - [`WalletError::ApprovalRefused`] for a claim that doesn't verify, approves another
    ///   request, or carries a certificate this app can't run with. Nothing is kept of it.
    /// - [`WalletError::EnrollmentConflict`] for another identity or claim than the one kept.
    /// - [`WalletError::EnrollmentUnavailable`] before [`Enrollment::prepare`].
    /// - [`WalletError::Storage`].
    pub async fn accept_approval(
        &self,
        reference: [u8; 16],
        identity: [u8; 32],
        claim: Vec<u8>,
    ) -> Result<(), WalletError> {
        let mut store = self.open(reference).await?;
        let same = match State::read(&store).await? {
            Some(State::Joined {
                identity: kept,
                claim_hash,
                ..
            }) => identity == kept && enc::hash(&claim) == claim_hash,
            Some(State::Approved {
                identity: kept,
                claim: kept_claim,
                ..
            }) => identity == kept && claim == kept_claim,
            Some(State::Pending {
                keys,
                request: Some(request),
            }) => {
                request.verify_approval(&keys, &identity, &claim)?;
                let state = State::Approved {
                    keys,
                    request,
                    identity,
                    claim,
                };
                return state.save(&mut store).await;
            }
            Some(State::Pending { request: None, .. }) | None => {
                return Err(WalletError::EnrollmentUnavailable)
            }
        };
        if same {
            Ok(())
        } else {
            Err(WalletError::EnrollmentConflict)
        }
    }

    /// Open the approved app, joining it if it hasn't joined yet (Paykit spec 3.2). `env` holds
    /// the store the app lives in from then on.
    ///
    /// It loads the app first and joins only when the store has none
    /// ([`Refusal::NotJoined`]). So a repeat after a stop at any point, between the join and the
    /// enrollment's last write too, opens the same app and never joins it twice.
    ///
    /// # Errors
    ///
    /// - [`WalletError::EnrollmentUnavailable`] before [`Enrollment::accept_approval`].
    /// - [`WalletError::EnrollmentConflict`] when the store's app belongs to another identity or
    ///   came from another approval.
    /// - The failure of the load or the join, and [`WalletError::Storage`]: repeat the call.
    pub async fn complete(
        &self,
        reference: [u8; 16],
        env: AppEnv,
        config: PaykitConfig,
        rail: Arc<dyn Rail>,
        timer: Arc<dyn Timer>,
    ) -> Result<Paykit, WalletError> {
        let mut store = self.open(reference).await?;
        let state = State::read(&store)
            .await?
            .ok_or(WalletError::EnrollmentUnavailable)?;
        let app_id = state.app_id();
        let load = || {
            Paykit::load(
                env.clone(),
                config.clone(),
                app_id,
                Arc::clone(&rail),
                Arc::clone(&timer),
            )
        };
        let (keys, request, identity, claim) = match state {
            State::Pending { .. } => return Err(WalletError::EnrollmentUnavailable),
            State::Joined { identity, .. } => {
                let app = load().await?;
                if app.identity() != identity {
                    return Err(WalletError::EnrollmentConflict);
                }
                return Ok(app);
            }
            State::Approved {
                keys,
                request,
                identity,
                claim,
            } => (keys, request, identity, claim),
        };
        let approved = request.verify_approval(&keys, &identity, &claim)?;
        let app = match load().await {
            Ok(app)
                if app.identity() == identity
                    && app.app().cert().hash() == approved.certificate =>
            {
                app
            }
            Ok(_) => return Err(WalletError::EnrollmentConflict),
            Err(PaykitError::Client(AppError::Refused(Refusal::NotJoined))) => {
                let join = JoinRequest {
                    identity,
                    keys,
                    request: approved.request,
                    approval: approved.approval,
                };
                Paykit::join(env, config, join, rail, timer).await?
            }
            Err(error) => return Err(error.into()),
        };
        let state = State::Joined {
            app_id,
            identity,
            claim_hash: enc::hash(&claim),
        };
        state.save(&mut store).await?;
        Ok(app)
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;
