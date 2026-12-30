use crate::{NativeWallet, WalletError, WalletHost, WalletScopes, WalletStore, WalletStoreSession};
use paykit_sdk::RequestedScopes;
use pubky_dispatch_client::app::Protocol;
use pubky_dispatch_client::store::StoreError;
use pubky_dispatch_core::{
    enc,
    keys::AppKeys,
    records::{
        check_caps, AppCert, AppRequest, AppRequestBody, Approval, ApprovalClaim, AuthRequest,
    },
    sig::SignedDoc,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use swap_protocol::SwapScope;

/// Installation information needed to open the user's authentication request.
#[derive(uniffi::Record)]
pub struct EnrollmentInfo {
    /// The 16-byte Dispatch App ID.
    pub app_id: Vec<u8>,
    /// The Homeserver capabilities the app asks for with its scopes, joined by `,`: its record
    /// and the folder of each of its roles, each `path:rw` (Paykit spec 3.4). The sign-in link
    /// carries them, with any further path the app needs after them.
    pub capabilities: String,
}
/// The original signed app request to deliver with the authentication exchange.
#[derive(uniffi::Record)]
pub struct EnrollmentRequest {
    /// The 16-byte Dispatch App ID.
    pub app_id: Vec<u8>,
    /// The hash of the original signed request.
    pub request_hash: Vec<u8>,
    /// The signed app request encoded as JSON for the original approval exchange.
    pub signed_request: Vec<u8>,
}
#[derive(Serialize, Deserialize)]
struct PendingRequest {
    signed: SignedDoc,
    secret: [u8; 32],
}
#[derive(Serialize, Deserialize)]
enum EnrollmentState {
    Pending {
        keys: AppKeys,
        request: Option<PendingRequest>,
    },
    Approved {
        keys: AppKeys,
        request: PendingRequest,
        identity: [u8; 32],
        claim: Vec<u8>,
    },
    Joined {
        app_id: [u8; 16],
        identity: [u8; 32],
        claim_hash: [u8; 32],
    },
}
impl EnrollmentState {
    fn id(&self) -> [u8; 16] {
        match self {
            Self::Pending { keys, .. } | Self::Approved { keys, .. } => keys.app_id_bytes(),
            Self::Joined { app_id, .. } => *app_id,
        }
    }
    async fn read(store: &Arc<WalletStoreSession>) -> Result<Option<Self>, WalletError> {
        store
            .get(b"enrollment")
            .await?
            .map(|v| serde_json::from_slice(&v).map_err(|_| StoreError::Corrupt.into()))
            .transpose()
    }
    async fn save(&self, store: &Arc<WalletStoreSession>) -> Result<(), WalletError> {
        Ok(store
            .put(
                b"enrollment",
                serde_json::to_vec(self).map_err(|_| StoreError::Corrupt)?,
            )
            .await?)
    }
}
pub(crate) fn fixed<const N: usize>(v: Vec<u8>, name: &str) -> Result<[u8; N], WalletError> {
    v.try_into().map_err(|_| WalletError::invalid(name))
}
/// A protected enrollment on this device. The store must exclude other owners across
/// all processes that can reach the same physical namespace.
#[derive(Clone, uniffi::Object)]
pub struct WalletEnrollment {
    store: Arc<dyn WalletStore>,
}
#[uniffi::export]
impl WalletEnrollment {
    /// Use the host's durable, fenced device store for enrollment and its original approval.
    #[uniffi::constructor]
    pub fn new(store: Arc<dyn WalletStore>) -> Arc<Self> {
        Arc::new(Self { store })
    }
}
impl WalletEnrollment {
    async fn with_store<T>(
        &self,
        reference: Vec<u8>,
        operation: impl AsyncFnOnce(&Arc<WalletStoreSession>) -> Result<T, WalletError>,
    ) -> Result<T, WalletError> {
        let id = fixed::<16>(reference, "enrollment reference")?;
        let store = WalletStoreSession::open(
            self.store.clone(),
            format!("paykit-enrollment/{}", enc::b64(&id)),
        )
        .await?;
        let owner = store.ownership.clone();
        let result = operation(&store).await;
        drop(store);
        if result.is_err() {
            owner.finish().await?;
        } else {
            // A completed enrollment step remains committed if releasing its
            // reference fails. A subsequent opener retries that exact token.
            let _ = owner.first_release().await;
        }
        result
    }
}
#[uniffi::export]
impl WalletEnrollment {
    /// Store a host-generated random 16-byte reference before starting. Repeating it
    /// returns the same installation after a device or caller restart. Pass the scopes
    /// `prepare_enrollment` gets: the capabilities to ask for follow from them.
    pub async fn begin_enrollment(
        &self,
        reference: Vec<u8>,
        scopes: WalletScopes,
    ) -> Result<EnrollmentInfo, WalletError> {
        let this = self.clone();
        crate::runtime::run(move || async move {
            let scopes = RequestedScopes::try_from(scopes)?;
            this.with_store(reference, async |store| {
                let state = match EnrollmentState::read(store).await? {
                    Some(state) => state,
                    None => {
                        let state = EnrollmentState::Pending {
                            keys: AppKeys::generate()
                                .map_err(|_| WalletError::RandomUnavailable)?,
                            request: None,
                        };
                        state.save(store).await?;
                        state
                    }
                };
                let id = state.id();
                Ok(EnrollmentInfo {
                    app_id: id.to_vec(),
                    capabilities: scopes.capabilities(&id),
                })
            })
            .await
        })
        .await
    }
    /// Sign the chosen scopes and bind them to the original Pubky authentication request
    /// (Paykit spec 3.1, 3.2, Dispatch wire 3.9). Retry with the same effective scope set.
    ///
    /// `capabilities` are those of the authentication request, joined by `,`:
    /// `EnrollmentInfo::capabilities`, and every further file or folder of the user's
    /// Homeserver the app needs, as `path:rw` to read and write it or `path:r` to read it. The
    /// user approves them with the app (Dispatch spec 3.4). A path in the Dispatch's own
    /// folders, one that covers another, more than 32 in all, and a value without one of
    /// `EnrollmentInfo::capabilities` for these scopes are `InvalidInput`, field
    /// `capabilities` (Dispatch wire 3.9 step 3, Paykit spec 3.4).
    pub async fn prepare_enrollment(
        &self,
        reference: Vec<u8>,
        client_id: String,
        client_key: Vec<u8>,
        capabilities: String,
        auth_secret: Vec<u8>,
        scopes: WalletScopes,
    ) -> Result<EnrollmentRequest, WalletError> {
        let this = self.clone();
        crate::runtime::run(move || async move {
            this.with_store(reference, async |store| {
                let (keys, request) = match EnrollmentState::read(store).await? {
                    Some(EnrollmentState::Pending { keys, request }) => (keys, request),
                    Some(EnrollmentState::Approved { keys, request, .. }) => (keys, Some(request)),
                    Some(EnrollmentState::Joined { .. }) | None => {
                        return Err(WalletError::EnrollmentUnavailable)
                    }
                };
                let auth = AuthRequest {
                    client_id,
                    client_key: fixed(client_key, "auth client key")?,
                    caps: capabilities,
                    secret: fixed(auth_secret, "auth secret")?,
                };
                let id = keys.app_id_bytes();
                let requested = RequestedScopes::try_from(scopes)?;
                let needed = requested.capabilities(&id);
                let scopes = requested.scopes;
                let signed = match request {
                    Some(prior) => {
                        let req =
                            AppRequest::verify(&prior.signed).map_err(|_| StoreError::Corrupt)?;
                        if req.body().app_id != id {
                            return Err(StoreError::Corrupt.into());
                        }
                        let original = &req.body().scopes;
                        if !req.binds(&auth)
                            || prior.secret != auth.secret
                            || original.len() != scopes.len()
                            || !scopes.iter().all(|scope| original.contains(scope))
                        {
                            return Err(WalletError::EnrollmentConflict);
                        }
                        req
                    }
                    None => {
                        let asked = |cap| auth.caps.split(',').any(|asked| asked == cap);
                        if check_caps(&auth.caps, &id).is_err() || !needed.split(',').all(asked) {
                            return Err(WalletError::invalid("capabilities"));
                        }
                        let body = AppRequestBody::new(&keys, scopes, &auth);
                        let req = AppRequest::sign(&keys, body)
                            .map_err(|_| WalletError::invalid("app request"))?;
                        EnrollmentState::Pending {
                            keys,
                            request: Some(PendingRequest {
                                signed: req.signed().clone(),
                                secret: auth.secret,
                            }),
                        }
                        .save(store)
                        .await?;
                        req
                    }
                };
                Ok(EnrollmentRequest {
                    app_id: id.to_vec(),
                    request_hash: signed.hash().to_vec(),
                    signed_request: serde_json::to_vec(signed.signed())
                        .map_err(|_| StoreError::Corrupt)?,
                })
            })
            .await
        })
        .await
    }
    /// Keep the selected identity's genuine companion and inner approval in protected
    /// storage before installation. Retrying an already verified approval is idempotent.
    /// A different identity or companion cannot replace the original (Dispatch wire 3.10).
    pub async fn accept_approval(
        &self,
        reference: Vec<u8>,
        identity: Vec<u8>,
        claim: Vec<u8>,
    ) -> Result<(), WalletError> {
        let this = self.clone();
        crate::runtime::run(move || async move {
            let identity = fixed(identity, "identity")?;
            this.with_store(reference, async |store| {
                match EnrollmentState::read(store).await? {
                    Some(EnrollmentState::Joined {
                        identity: original,
                        claim_hash,
                        ..
                    }) => {
                        if identity != original || enc::hash(&claim) != claim_hash {
                            return Err(WalletError::EnrollmentConflict);
                        }
                    }
                    Some(EnrollmentState::Approved {
                        identity: original,
                        claim: previous,
                        ..
                    }) => {
                        if identity != original || claim != previous {
                            return Err(WalletError::EnrollmentConflict);
                        }
                    }
                    Some(EnrollmentState::Pending {
                        keys,
                        request: Some(request),
                    }) => {
                        request.verify_approval(&keys, &identity, &claim)?;
                        EnrollmentState::Approved {
                            keys,
                            request,
                            identity,
                            claim,
                        }
                        .save(store)
                        .await?;
                    }
                    _ => return Err(WalletError::EnrollmentUnavailable),
                }
                Ok(())
            })
            .await
        })
        .await
    }
}

impl PendingRequest {
    fn verify_approval(
        &self,
        keys: &AppKeys,
        identity: &[u8; 32],
        claim: &[u8],
    ) -> Result<(AppRequest, Vec<u8>, [u8; 32], bool), WalletError> {
        let request = AppRequest::verify(&self.signed).map_err(|_| StoreError::Corrupt)?;
        if request.body().app_id != keys.app_id_bytes() {
            return Err(StoreError::Corrupt.into());
        }
        let auth = AuthRequest {
            client_id: request.body().client_id.clone(),
            client_key: request.body().client_key,
            caps: request.body().caps.clone(),
            secret: self.secret,
        };
        let companion =
            ApprovalClaim::from_plaintext(claim).map_err(|_| WalletError::ApprovalRefused)?;
        let approval = companion
            .verify(identity, &auth)
            .map_err(|_| WalletError::ApprovalRefused)?;
        let protocol = paykit_sdk::PaykitProtocol::new();
        let approved = Approval::read(
            approval,
            &request,
            identity,
            &keys.bundle_secret(),
            &|scope| {
                protocol.has_keys(scope) || SwapScope::parse(scope).is_some_and(SwapScope::has_keys)
            },
        )
        .map_err(|_| WalletError::ApprovalRefused)?;
        let swap = wallet_certificate(&request.body().scopes, &approved.cert)
            .ok_or(WalletError::ApprovalRefused)?;
        Ok((request, approval.to_vec(), approved.cert.hash(), swap))
    }
}

/// Whether a wallet takes the approval's `cert` for a request that asked for `requested`, and
/// whether it then runs `swap`; `None` refuses it. It passes the check each of the wallet's
/// protocols makes of an own certificate, the same as at the join: Paykit's refuses one that
/// lacks a scope or a permission, and takes one that holds more or fewer of Paykit's scopes
/// than the request asked for (Paykit spec 3.2). Beside `swap`, an approval also holds no
/// permission that its scopes don't need, while a certificate the wallet holds or renews into
/// may (`specs/swap/spec.md` Section 2). Each protocol's own check leaves the other's scopes
/// alone, so the wallet checks the set:
///
/// - at least one Paykit scope, since a wallet is a Paykit App (Paykit spec 3.3);
/// - no scope of a protocol the wallet doesn't run;
/// - of swap's scopes, only `swap`, and only when the request asked for it: a wallet never
///   provides swaps (`specs/swap/spec.md` Section 2);
/// - `swap` when the request asked for it: the signer issues the scopes requested, and a user
///   may decline only Homeserver paths (Dispatch wire 3.9).
fn wallet_certificate(requested: &[String], cert: &AppCert) -> Option<bool> {
    use swap_protocol::scopes::is_own_root;
    let root = |scope: &String| scope.split(':').next().unwrap_or_default().to_owned();
    paykit_lib::scopes::check_own_certificate(cert).ok()?;
    crate::wallet::wallet_swap().check_approval(cert).ok()?;
    let granted = cert.scopes();
    if !paykit_lib::scopes::holds_paykit_scope(granted) {
        return None;
    }
    let mut swap = false;
    for scope in granted {
        if is_own_root(scope) {
            if SwapScope::parse(scope) != Some(SwapScope::Swap) || !requested.contains(scope) {
                return None;
            }
            swap = true;
        } else if !paykit_lib::scopes::is_paykit_root(&root(scope)) {
            return None;
        }
    }
    if !swap && requested.iter().any(|scope| is_own_root(scope)) {
        return None;
    }
    Some(swap)
}

#[uniffi::export]
impl WalletHost {
    /// Install the wallet from its protected original approval (Paykit spec 3.2). Repeating
    /// this operation after either commit opens the same application.
    pub async fn complete_enrollment(
        &self,
        reference: Vec<u8>,
    ) -> Result<Arc<NativeWallet>, WalletError> {
        let this = self.clone();
        crate::runtime::run(move || async move {
            use paykit_sdk::{JoinRequest, Paykit, PaykitError};
            use pubky_dispatch_client::app::{AppError, Refusal};

            let enrollment = WalletEnrollment {
                store: this.store.clone(),
            };
            enrollment
                .with_store(reference, async |store| {
                    let state = EnrollmentState::read(store)
                        .await?
                        .ok_or(WalletError::EnrollmentUnavailable)?;
                    let id = state.id();
                    match state {
                        EnrollmentState::Pending { .. } => Err(WalletError::EnrollmentUnavailable),
                        EnrollmentState::Joined { identity, .. } => {
                            this.open_wallet(id, async |env| {
                                let app = this.load_app(env, id).await?;
                                if app.identity() != identity {
                                    return Err(WalletError::EnrollmentConflict);
                                }
                                Ok(app)
                            })
                            .await
                        }
                        EnrollmentState::Approved {
                            keys,
                            request,
                            identity,
                            claim,
                        } => {
                            let (request, approval, certificate, swap) =
                                request.verify_approval(&keys, &identity, &claim)?;
                            let host: &WalletHost = &this;
                            host.open_wallet(id, async move |env| {
                                let app = match host.load_app(env.clone(), id).await {
                                    Ok(app)
                                        if app.identity() == identity
                                            && app.app().cert().hash() == certificate =>
                                    {
                                        app
                                    }
                                    Ok(_) => return Err(WalletError::EnrollmentConflict),
                                    Err(PaykitError::Client(AppError::Refused(
                                        Refusal::NotJoined,
                                    ))) => {
                                        // An app approved for `swap` runs that protocol beside
                                        // Paykit from its join (`specs/swap/spec.md` Section 2).
                                        let join = JoinRequest {
                                            identity,
                                            keys,
                                            request,
                                            approval,
                                        };
                                        if swap {
                                            Paykit::join_with_protocols(
                                                env,
                                                host.config.clone(),
                                                join,
                                                host.rail.clone(),
                                                host.timer.clone(),
                                                crate::wallet::with_swap,
                                            )
                                            .await?
                                        } else {
                                            Paykit::join(
                                                env,
                                                host.config.clone(),
                                                join,
                                                host.rail.clone(),
                                                host.timer.clone(),
                                            )
                                            .await?
                                        }
                                    }
                                    Err(error) => return Err(error.into()),
                                };
                                EnrollmentState::Joined {
                                    app_id: id,
                                    identity,
                                    claim_hash: enc::hash(&claim),
                                }
                                .save(store)
                                .await?;
                                Ok(app)
                            })
                            .await
                        }
                    }
                })
                .await
        })
        .await
    }
}

#[cfg(test)]
mod wallet_certificate_tests {
    use super::*;
    use pubky_dispatch_client::testing::{issue_cert, AppSpec, Seeds, TestIdentity};
    use pubky_dispatch_core::scopes::Permission;

    fn requested(wallet: WalletScopes) -> RequestedScopes {
        RequestedScopes::try_from(wallet).unwrap()
    }

    fn paykit() -> RequestedScopes {
        requested(WalletScopes {
            contacts: true,
            ..Default::default()
        })
    }

    fn swap() -> RequestedScopes {
        requested(WalletScopes {
            contacts: true,
            swap: true,
            ..Default::default()
        })
    }

    fn certificate(scopes: &[String], permissions: &[Permission]) -> AppCert {
        let identity = TestIdentity::new(&Seeds::default(), "alice");
        let names: Vec<&str> = scopes.iter().map(String::as_str).collect();
        let spec = AppSpec::new(&names).with_permissions(permissions);
        issue_cert(identity.key(), &identity.app_keys("wallet"), &spec, 1_000).unwrap()
    }

    /// What a wallet that asked for `requested` answers to a certificate for `scopes` with
    /// `permissions`.
    fn answer(requested: &[String], scopes: &[String], permissions: &[Permission]) -> Option<bool> {
        wallet_certificate(requested, &certificate(scopes, permissions))
    }

    /// `scopes` and `more`.
    fn with(scopes: &[String], more: &str) -> Vec<String> {
        [scopes, &[more.to_owned()]].concat()
    }

    #[test]
    fn test_wallet_certificate_takes_what_it_asked_for() {
        for (asked, runs_swap) in [(paykit(), false), (swap(), true)] {
            assert_eq!(
                answer(&asked.scopes, &asked.scopes, &asked.permissions),
                Some(runs_swap)
            );
        }
    }

    #[test]
    fn test_wallet_certificate_takes_more_or_fewer_of_paykit() {
        // A permission Paykit's scopes don't need, and a scope this version doesn't know: an
        // app takes its own certificate that holds more (Paykit spec 3.2).
        let paykit = paykit();
        assert_ne!(paykit.permissions, Permission::ALL);
        for scopes in [&paykit.scopes, &with(&paykit.scopes, "paykit_future")] {
            assert_eq!(
                answer(&paykit.scopes, scopes, &Permission::ALL),
                Some(false)
            );
        }
        // More and fewer of Paykit's scopes than the request asked for: what the wallet may do
        // follows the certificate.
        let both = requested(WalletScopes {
            pay: true,
            ..Default::default()
        });
        for (asked, granted) in [(&paykit, &both), (&both, &paykit)] {
            assert_eq!(
                answer(&asked.scopes, &granted.scopes, &granted.permissions),
                Some(false)
            );
        }
    }

    #[test]
    fn test_wallet_certificate_refuses_what_it_cannot_run_with() {
        let (paykit, swap) = (paykit(), swap());
        // `swap` the request didn't ask for.
        assert_eq!(
            answer(&paykit.scopes, &swap.scopes, &swap.permissions),
            None
        );
        // The provider's scope.
        let provide = with(&swap.scopes, "swap_provide");
        assert_eq!(answer(&provide, &provide, &Permission::ALL), None);
        // A name under swap's root the protocol doesn't define.
        for undefined in ["swap_x", "swap:label"] {
            let odd = with(&paykit.scopes, undefined);
            assert_eq!(answer(&odd, &odd, &swap.permissions), None);
        }
        // No Paykit scope.
        let only_swap = vec!["swap".to_owned()];
        assert_eq!(
            answer(&swap.scopes, &only_swap, SwapScope::Swap.permissions()),
            None
        );
        // An approval that drops the `swap` asked for.
        assert_eq!(
            answer(&swap.scopes, &paykit.scopes, &paykit.permissions),
            None
        );
        // Another protocol's scope.
        let chat = with(&swap.scopes, "chat");
        assert_eq!(answer(&chat, &chat, &swap.permissions), None);
        // A scope without one it requires (Paykit spec 3.1).
        let alone = vec!["paykit_manage_contacts".to_owned()];
        assert_eq!(answer(&alone, &alone, &Permission::ALL), None);
        // One permission missing, and, beside `swap`, one more than the scopes need, which
        // that protocol refuses in an approval (`specs/swap/spec.md` Section 2).
        for asked in [&paykit, &swap] {
            let fewer = &asked.permissions[1..];
            assert_eq!(answer(&asked.scopes, &asked.scopes, fewer), None);
        }
        assert_ne!(swap.permissions, Permission::ALL);
        assert_eq!(answer(&swap.scopes, &swap.scopes, &Permission::ALL), None);
    }

    /// A later signer may give a scope one more permission. A wallet that runs swaps renews into
    /// such a certificate and goes on with it; an approval with it is refused all the same.
    #[test]
    fn test_wallet_certificate_renewed_with_more_permissions_runs_on() {
        let swap = swap();
        let (paykit, wallet_swap) = (
            paykit_sdk::PaykitProtocol::new(),
            crate::wallet::wallet_swap(),
        );
        let runs = |cert: &AppCert| {
            let protocols: [&dyn Protocol; 2] = [&paykit, &wallet_swap];
            let mut checks = protocols.iter().map(|p| p.check_own_certificate(cert));
            checks.all(|check| check.is_ok())
        };
        assert!(runs(&certificate(&swap.scopes, &swap.permissions)));
        let more = certificate(&swap.scopes, &Permission::ALL);
        assert!(runs(&more));
        assert_eq!(wallet_certificate(&swap.scopes, &more), None);
        assert!(!runs(&certificate(&swap.scopes, &swap.permissions[1..])));
    }
}
