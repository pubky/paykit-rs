//! The identity's apps, for a wallet that holds the identity key and is the identity's
//! signer: review another app's request to join, list the apps and revoke one (Paykit spec
//! 3.1, 3.2; Dispatch spec 3.2, 12.1, 12.2). The rules are the Dispatch signer's; these calls
//! open the signer the wallet already has and show its answers.

use crate::{
    self_enroll::{map_signer_error, own_keyring, paykit_protocols, stored_origin},
    SignerStore, WalletError, WalletHost,
};
use paykit_lib::scopes::{PaykitScope, ScopeName};
use pubky_dispatch_client::{
    approval::ApprovalLink,
    store::{client_namespace, StoreHandle},
};
use pubky_dispatch_core::{
    records::{app_record_path, AppCert},
    scopes::Permission,
};
use pubky_dispatch_signer::{
    AppStanding, AppSummary, IdentityKeyring, Refusal, Signer, SignerError, SignerStatus,
    UserConfirmed,
};
use std::sync::Arc;
use swap_protocol::SwapScope;
use zeroize::Zeroizing;

/// A scope an app asks for or holds (Paykit spec 3.1; `specs/swap/spec.md` Section 2).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum AppScope {
    /// `paykit_pay`: act as payer (Paykit spec 3.1).
    Pay,
    /// `paykit_request`: act as payee, under every label (Paykit spec 3.1).
    Request,
    /// `paykit_request:<label>`: act as payee under this label only (Paykit spec 3.1, 3.5).
    RequestLabel {
        /// The label.
        label: String,
    },
    /// `paykit_settlements`: read and write the marks of the settlements the identity's payee
    /// apps have credited (Paykit spec 3.1).
    Settlements,
    /// `paykit_recovery`: read and publish recovery reports (Paykit spec 3.1).
    Recovery,
    /// `paykit_allowance`: Allowance messages and records (Paykit spec 3.1).
    Allowance,
    /// `paykit_allowance_execute`: act as an Allowance executor (Paykit spec 3.1).
    AllowanceExecute,
    /// `paykit_contacts`: read the kept peers, the reply grants and the deny list (Paykit spec
    /// 3.1).
    Contacts,
    /// `paykit_manage_contacts`: change the kept peers, the reply grants and the deny list
    /// (Paykit spec 3.1).
    ManageContacts,
    /// `paykit_ext:<prefix>`: the extension message kinds with this prefix (Paykit spec 3.1,
    /// 3.3).
    Extension {
        /// The prefix.
        prefix: String,
    },
    /// `swap`: swap as an owner (`specs/swap/spec.md` Section 2).
    Swap,
    /// `swap_provide`: provide swaps (`specs/swap/spec.md` Section 2).
    SwapProvide,
    /// A scope these bindings don't know, asked for in a request or held by an app another
    /// signer approved. A review never shows one: the signer refuses a request for it (Dispatch
    /// wire 3.9 step 1).
    Other {
        /// The scope's name.
        name: String,
    },
}

impl From<&String> for AppScope {
    fn from(name: &String) -> Self {
        match (PaykitScope::classify(name), SwapScope::parse(name)) {
            (ScopeName::Paykit(scope), _) => match scope {
                PaykitScope::Pay => Self::Pay,
                PaykitScope::Request => Self::Request,
                PaykitScope::RequestLabel(label) => Self::RequestLabel {
                    label: label.as_str().into(),
                },
                PaykitScope::Settlements => Self::Settlements,
                PaykitScope::Recovery => Self::Recovery,
                PaykitScope::Allowance => Self::Allowance,
                PaykitScope::AllowanceExecute => Self::AllowanceExecute,
                PaykitScope::Contacts => Self::Contacts,
                PaykitScope::ManageContacts => Self::ManageContacts,
                PaykitScope::Extension(prefix) => Self::Extension {
                    prefix: prefix.as_str().into(),
                },
            },
            (_, Some(SwapScope::Swap)) => Self::Swap,
            (_, Some(SwapScope::SwapProvide)) => Self::SwapProvide,
            (_, None) => Self::Other { name: name.clone() },
        }
    }
}

/// What an app may do at the Dispatch (Dispatch spec 3.2). The signer derives the list from
/// the scopes (Paykit spec 3.2); an app can't ask for a permission.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum AppPermission {
    /// `claims.read`: read the claims payments are made on.
    ClaimsRead,
    /// `claims.write`: write those claims.
    ClaimsWrite,
    /// `lists.read`: read the peer and deny lists.
    ListsRead,
    /// `lists.manage`: change the kept peers and the deny list, and remove reply grants.
    ListsManage,
    /// `reply.add`: let a counterparty reply.
    ReplyAdd,
}

impl From<&Permission> for AppPermission {
    fn from(permission: &Permission) -> Self {
        match permission {
            Permission::ClaimsRead => Self::ClaimsRead,
            Permission::ClaimsWrite => Self::ClaimsWrite,
            Permission::ListsRead => Self::ListsRead,
            Permission::ListsManage => Self::ListsManage,
            Permission::ReplyAdd => Self::ReplyAdd,
        }
    }
}

/// An app's request as its sign-in link carries it (Dispatch wire 3.9, 3.10.1).
#[derive(Clone, uniffi::Record)]
pub struct AppRequestView {
    /// The 16-byte App ID, derived from the key that signed the request (Dispatch wire 3.1).
    pub app_id: Vec<u8>,
    /// UNVERIFIED: the client ID, a text the app chose for itself, as in
    /// `AppReviewView::client_id`.
    pub client_id: String,
    /// The scopes asked for (Paykit spec 3.1), one no protocol here knows included.
    pub scopes: Vec<AppScope>,
    /// The 32-byte public key of the identity the link is made to, if it names one.
    pub expected_signer: Option<Vec<u8>>,
}

/// Read which app asks to join in a sign-in link, without the identity key: for a wallet whose
/// identity another app signs for, to recognize an app it knows by its App ID.
///
/// An answer proves that the holder of the App ID's key made this request for this sign-in
/// (Dispatch wire 3.9 steps 1 and 2). It proves neither who shows the link nor what the app
/// calls itself. It doesn't say what permissions the app would get, whether it is listed
/// already or whether the request can be approved: only the identity's signer can, as
/// `WalletHost::review_app` does where this wallet is the signer.
///
/// A link that doesn't read or verify is `InvalidInput`, field `sign-in link`. The link holds
/// the sign-in secret: keep it out of logs.
#[uniffi::export]
pub fn read_app_request(link: String) -> Result<AppRequestView, WalletError> {
    let link = parse_link(link)?;
    let request = link.request().body();
    Ok(AppRequestView {
        app_id: request.app_id.into(),
        client_id: request.client_id.clone(),
        scopes: request.scopes.iter().map(AppScope::from).collect(),
        expected_signer: link.expected_signer().map(|identity| identity.to_vec()),
    })
}

/// The verified request of a sign-in link, whose text, which holds the secret, is wiped.
fn parse_link(link: String) -> Result<ApprovalLink, WalletError> {
    let link = Zeroizing::new(link);
    ApprovalLink::parse(&link).map_err(|_| WalletError::invalid("sign-in link"))
}

/// What to show the user about an app that asks to join the identity (Dispatch spec 12.1 step
/// 1, Dispatch wire 3.9).
#[derive(Clone, uniffi::Record)]
pub struct AppReviewView {
    /// The 16-byte App ID, derived from the key that signed the request (Dispatch wire 3.1).
    pub app_id: Vec<u8>,
    /// UNVERIFIED: the client ID, a text the app chose for itself. Any app can send any text
    /// here, another app's name included. Show it only as what the app calls itself, never as
    /// proof of who asks (Dispatch wire 3.9).
    pub client_id: String,
    /// The scopes asked for (Paykit spec 3.1).
    pub scopes: Vec<AppScope>,
    /// The Dispatch permissions those scopes bring (Paykit spec 3.2).
    pub permissions: Vec<AppPermission>,
    /// The Homeserver capabilities asked for, as `path:rw` joined by `,` (Dispatch wire 3.9
    /// step 3).
    pub capabilities: String,
    /// The origin of the Dispatch the app would join: the identity's own, whatever the link
    /// proposes (Dispatch wire 3.10.1).
    pub dispatch_origin: String,
    /// True when the identity already lists this app with the same keys: approving replaces
    /// its certificate, with the scopes asked for (Dispatch wire 3.9 step 5).
    pub renews: bool,
}

/// An app's request to join the identity, checked by the identity's signer
/// (`WalletHost::review_app`). Nothing is signed or sent for it.
#[derive(uniffi::Object)]
pub struct ReviewedApp {
    summary: AppReviewView,
}

#[uniffi::export]
impl ReviewedApp {
    /// What to show the user (Dispatch spec 12.1 step 1).
    pub fn summary(&self) -> AppReviewView {
        self.summary.clone()
    }
}

/// Where an app of the identity stands, as this device's signer records show it (Dispatch
/// spec 12.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum AppStandingView {
    /// Approved and listed in `identity.json`.
    Listed,
    /// The user revoked it, and `identity.json` still lists it: call `WalletHost::revoke_app`
    /// again to finish.
    Revoking {
        /// Whether the Dispatch took the revocation, so it serves the app no more.
        at_dispatch: bool,
    },
    /// Removed for good. Its App ID is never approved again.
    Removed,
    /// A standing these bindings don't know.
    Unknown,
}

impl From<AppStanding> for AppStandingView {
    fn from(standing: AppStanding) -> Self {
        match standing {
            AppStanding::Listed => Self::Listed,
            AppStanding::Revoking { at_dispatch } => Self::Revoking { at_dispatch },
            AppStanding::Removed => Self::Removed,
            _ => Self::Unknown,
        }
    }
}

/// One app of the identity (Dispatch spec 3.2, 12.2). The signer keeps no name for it.
#[derive(Clone, uniffi::Record)]
pub struct AppSummaryView {
    /// The 16-byte App ID (Dispatch wire 3.1).
    pub app_id: Vec<u8>,
    /// Where the app stands.
    pub standing: AppStandingView,
    /// The scopes its certificate holds; `None` for a removed app, and for one whose
    /// certificate this device doesn't hold.
    pub scopes: Option<Vec<AppScope>>,
    /// When that certificate expires, in Unix milliseconds; `None` as for `scopes`.
    pub expires_at_ms: Option<u64>,
}

impl From<AppSummary> for AppSummaryView {
    fn from(app: AppSummary) -> Self {
        Self {
            app_id: app.app_id.into(),
            standing: app.standing.into(),
            scopes: app
                .cert
                .as_ref()
                .map(|cert| cert.scopes().iter().map(AppScope::from).collect()),
            expires_at_ms: app.cert.as_ref().map(AppCert::expires_at),
        }
    }
}

/// A revocation the signer keeps, and what the host still does for it (Dispatch spec 12.2).
#[derive(Clone, uniffi::Record)]
pub struct RevokedApp {
    /// How far the revocation is: `Removed` once it is done; while `Revoking`, call
    /// `WalletHost::revoke_app` again.
    pub standing: AppStandingView,
    /// The path that names the app in its Homeserver grants. The signer revokes no grant:
    /// until the host revokes every grant of the identity naming this path, whatever
    /// `standing` says, the app can still write there (Dispatch spec 3.4, 12.2 step 1).
    pub app_record_path: String,
}

/// A signer's failure in these calls. A device that isn't the identity's signer is told apart
/// and never asked to restore: another app or device may sign, and stays the signer.
fn call_error(error: SignerError) -> WalletError {
    match error {
        SignerError::NotNamed { .. }
        | SignerError::HandedOver { .. }
        | SignerError::Refused(Refusal::NotSetUp | Refusal::FirstAccountPresent) => {
            WalletError::NotSigner
        }
        other => map_signer_error(other),
    }
}

/// Refuse the wallet's own app, whose client records this store holds: it is approved with
/// `WalletHost::approve_own_enrollment`, and revoking it would cut the wallet off for good.
async fn refuse_own_app(store: &Arc<SignerStore>, app_id: &[u8; 16]) -> Result<(), WalletError> {
    let records = StoreHandle::new(store.clone())
        .scan(&client_namespace(app_id), &[], None, 1)
        .await?;
    if records.is_empty() {
        Ok(())
    } else {
        Err(WalletError::ApprovalRefused)
    }
}

impl WalletHost {
    /// Run `work` with the signer this store holds for the identity, then close it. It never
    /// creates or restores one, and runs nothing where the records name another signer.
    pub(crate) async fn with_signer<T: Send + 'static>(
        &self,
        keyring: IdentityKeyring,
        work: impl AsyncFnOnce(&mut Signer, &Arc<SignerStore>) -> Result<T, WalletError>,
    ) -> Result<T, WalletError> {
        let store = SignerStore::new(self.store.clone());
        let env = self.signer_env(keyring.public_key(), &store, paykit_protocols()?);
        let mut signer = match Signer::open(env, keyring).await {
            Ok(signer) => signer,
            Err(error) => {
                let _ = store.finish_leases().await;
                return Err(call_error(error));
            }
        };
        let answer = match signer.status() {
            SignerStatus::ManagedBy { .. } | SignerStatus::FirstAccountPresent => {
                Err(WalletError::NotSigner)
            }
            _ => work(&mut signer, &store).await,
        };
        let closed = signer.close().await;
        let released = store.finish_leases().await;
        let answer = answer?;
        closed.map_err(call_error)?;
        released?;
        Ok(answer)
    }
}

#[uniffi::export]
impl WalletHost {
    /// Check another app's request to join the identity, from its sign-in link, with the
    /// signer this wallet holds, and answer what to show the user (Paykit spec 3.1, 3.2;
    /// Dispatch spec 12.1; Dispatch wire 3.9, 3.10.1). Which apps to approve is the wallet's
    /// choice.
    ///
    /// Nothing is signed, sent or kept, and no signer is created. A link that doesn't read is
    /// `InvalidInput`, field `sign-in link`. `ApprovalRefused` answers a request made to
    /// another identity, the wallet's own app, scopes that are unknown or break their
    /// protocol's rules, and an App ID removed earlier. `NotSigner` answers a device that
    /// isn't the identity's signer. This reads the device's own records, so a take-over by
    /// another signer it hasn't seen yet passes here, and the signer refuses it at the
    /// approval, before it signs.
    ///
    /// The link holds the sign-in secret: keep it out of logs. The wallet can stay open. The
    /// identity secret is handled as in `WalletHost::approve_own_enrollment`.
    pub async fn review_app(
        &self,
        identity_secret: Vec<u8>,
        link: String,
    ) -> Result<Arc<ReviewedApp>, WalletError> {
        // Both are taken before either is refused, so both secrets are wiped.
        let (keyring, link) = (own_keyring(identity_secret), parse_link(link));
        let (keyring, link) = (keyring?, link?);
        if link
            .expected_signer()
            .is_some_and(|named| *named != keyring.public_key())
        {
            return Err(WalletError::ApprovalRefused);
        }
        let this = self.clone();
        crate::runtime::run(move || async move {
            this.with_signer(keyring, async |signer, store| {
                refuse_own_app(store, &link.request().body().app_id).await?;
                let review = signer
                    .review(link.request().signed(), link.auth())
                    .map_err(call_error)?;
                let dispatch_origin = stored_origin(signer)
                    .map_err(call_error)?
                    .ok_or(WalletError::NotSigner)?;
                Ok(Arc::new(ReviewedApp {
                    summary: AppReviewView {
                        app_id: review.app_id.into(),
                        client_id: link.auth().client_id.clone(),
                        scopes: review.scopes.iter().map(AppScope::from).collect(),
                        permissions: review.permissions.iter().map(AppPermission::from).collect(),
                        capabilities: review.asked_caps.clone(),
                        dispatch_origin,
                        renews: review.renews,
                    },
                }))
            })
            .await
        })
        .await
    }

    /// The identity's apps, the wallet's own included, then those removed, as this device's
    /// signer records show them (Dispatch spec 3.2, 12.2). Nothing is sent.
    ///
    /// `NotSigner` answers a device that isn't the identity's signer. The wallet can stay
    /// open. The identity secret is handled as in `WalletHost::approve_own_enrollment`.
    pub async fn apps(&self, identity_secret: Vec<u8>) -> Result<Vec<AppSummaryView>, WalletError> {
        let keyring = own_keyring(identity_secret)?;
        let this = self.clone();
        crate::runtime::run(move || async move {
            this.with_signer(keyring, async |signer, _| {
                let apps = signer.apps().map_err(call_error)?;
                Ok(apps.into_iter().map(AppSummaryView::from).collect())
            })
            .await
        })
        .await
    }

    /// Revoke an app of the identity for good: the Dispatch stops serving it, and
    /// `identity.json` no longer lists it (Dispatch spec 12.2). Call it only once the user has
    /// seen which app it is and that the app can come back only with new keys, and confirmed.
    ///
    /// An answer means the revocation is kept, and `RevokedApp` says what is left: revoke the
    /// app's Homeserver grants at once, and call this again while the standing is `Revoking`.
    /// Calling it for a removed app changes nothing and answers the same. After an error,
    /// `WalletHost::apps` shows whether the app is still listed.
    ///
    /// The wallet's own app is `ApprovalRefused`: revoking it would cut the wallet off. An App
    /// ID the identity doesn't have is `InvalidInput`, field `app id`. `NotSigner` answers a
    /// device that isn't the identity's signer: the app is still connected, and is revoked
    /// where the identity signs. The wallet can stay open. The identity secret is handled as in
    /// `WalletHost::approve_own_enrollment`.
    pub async fn revoke_app(
        &self,
        identity_secret: Vec<u8>,
        app_id: Vec<u8>,
    ) -> Result<RevokedApp, WalletError> {
        let keyring = own_keyring(identity_secret)?;
        let app_id: [u8; 16] = crate::fixed(app_id, "app id")?;
        let this = self.clone();
        crate::runtime::run(move || async move {
            this.with_signer(keyring, async |signer, store| {
                refuse_own_app(store, &app_id).await?;
                // Finishes what an earlier call left. The revocation doesn't depend on it: it
                // reaches the Dispatch also where nothing can be signed now (Dispatch spec 12.2).
                let _ = signer.resume().await;
                let revoked = signer
                    .revoke(app_id, None, UserConfirmed::shown_and_confirmed())
                    .await;
                let apps = signer.apps().map_err(call_error)?;
                let standing = apps
                    .iter()
                    .find(|app| app.app_id == app_id)
                    .map(|app| app.standing);
                let standing = match (standing, revoked) {
                    // Another signer took over: the app stays listed there, also where this
                    // device's records already keep the revocation.
                    (_, Err(error @ SignerError::NotNamed { .. })) => {
                        return Err(call_error(error))
                    }
                    (Some(kept @ (AppStanding::Revoking { .. } | AppStanding::Removed)), _) => kept,
                    (_, Ok(_)) => AppStanding::Removed,
                    (_, Err(SignerError::Refused(Refusal::NotListed))) => {
                        return Err(WalletError::invalid("app id"));
                    }
                    (_, Err(error)) => return Err(call_error(error)),
                };
                Ok(RevokedApp {
                    standing: standing.into(),
                    app_record_path: app_record_path(&app_id),
                })
            })
            .await
        })
        .await
    }
}
