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
    app::{AppError, Refusal as AppRefusal},
    approval::ApprovalLink,
    error::{ClientError, TransportError},
    store::{client_namespace, StoreHandle},
};
use pubky_dispatch_core::{
    http::Retry,
    records::{app_record_path, AppCert, IdentityDoc, PathAccess, IDENTITY_PATH},
    scopes::Permission,
    sig::SignedDoc,
};
use pubky_dispatch_signer::{
    AppReview, AppStanding, AppSummary, AskedPath, IdentityKeyring, Refusal, Signer, SignerError,
    SignerStatus, UserConfirmed,
};
use std::sync::{Arc, Mutex};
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
    /// The 32-byte hash of the signed request, by which its approval names it (Dispatch wire
    /// 3.10). Where the app's service signs a statement about the request, such as which
    /// account it is for, compare the hash the statement names with this one: every other
    /// request, also of the same app, has another.
    pub request_hash: Vec<u8>,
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
    let link = parse_link(&Zeroizing::new(link))?;
    let request = link.request().body();
    Ok(AppRequestView {
        app_id: request.app_id.into(),
        client_id: request.client_id.clone(),
        scopes: request.scopes.iter().map(AppScope::from).collect(),
        expected_signer: link.expected_signer().map(|identity| identity.to_vec()),
        request_hash: link.request().hash().to_vec(),
    })
}

/// The verified request of a sign-in link. Its text holds the secret, so callers wipe it.
fn parse_link(link: &str) -> Result<ApprovalLink, WalletError> {
    ApprovalLink::parse(link).map_err(|_| WalletError::invalid("sign-in link"))
}

/// What an app may do at a path of its Homeserver grant (Dispatch spec 3.4, Dispatch wire 3.9).
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum PathAccessKind {
    /// Read only.
    Read,
    /// Read and write.
    ReadWrite,
}

/// One Homeserver path an app asks for beside its own record and backup folder (Dispatch spec
/// 3.4, Dispatch wire 3.9). Show it as it is, with its access.
#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct GrantPathView {
    /// The path: a folder and everything in it when it ends in `/`, one file otherwise.
    pub path: String,
    /// What the app may do there.
    pub access: PathAccessKind,
    /// What the path is for, in the words of the protocol that added it; `None` for a path the
    /// app asks for itself, which no protocol explains.
    pub purpose: Option<String>,
}

impl From<&AskedPath> for GrantPathView {
    fn from(asked: &AskedPath) -> Self {
        Self {
            path: asked.path.clone(),
            access: match asked.access {
                PathAccess::Read => PathAccessKind::Read,
                PathAccess::ReadWrite => PathAccessKind::ReadWrite,
            },
            purpose: asked.purpose.clone(),
        }
    }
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
    /// The Homeserver capabilities asked for, each `path:rw` or `path:r`, joined by `,`
    /// (Dispatch wire 3.9 step 3).
    pub capabilities: String,
    /// The paths among `capabilities` beside the app's own record and backup folder, in the
    /// order the app names them. The user's one yes approves them with the app.
    pub grant_paths: Vec<GrantPathView>,
    /// The origin of the Dispatch the app would join: the identity's own, whatever the link
    /// proposes (Dispatch wire 3.10.1).
    pub dispatch_origin: String,
    /// True when the identity already lists this app with the same keys: approving replaces
    /// its certificate, with the scopes asked for (Dispatch wire 3.9 step 5).
    pub renews: bool,
}

/// An app's request to join the identity, checked by the identity's signer
/// (`WalletHost::review_app`). Nothing is signed or sent for it before `ReviewedApp::approve`.
/// It keeps the sign-in secret until `ReviewedApp::approve` uses the review up: let it go once
/// the user has decided.
#[derive(uniffi::Object)]
pub struct ReviewedApp {
    summary: AppReviewView,
    /// The review, until an approval takes it: one review is one yes of the user (Dispatch wire
    /// 3.10.1).
    pub(crate) review: Arc<Mutex<Option<AppReview>>>,
    pub(crate) host: WalletHost,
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
    /// The user revoked it, and the published `identity.json` still lists it: call
    /// `WalletHost::revoke_app` again to finish.
    Revoking {
        /// Whether the Dispatch took the revocation, so it serves the app no more.
        at_dispatch: bool,
    },
    /// Removed for good: its App ID is never approved again. `WalletHost::apps` shows it once
    /// the Dispatch took the removal, `WalletHost::revoke_app` only once `identity.json` is
    /// published without the app too.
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
    /// The path whose Homeserver grants the host revokes once `standing` isn't `Listed`, also
    /// after `WalletHost::revoke_app` returned an error; see `RevokedApp::app_record_path`.
    pub app_record_path: String,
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
            app_record_path: app_record_path(&app.app_id),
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
pub(crate) fn call_error(error: SignerError) -> WalletError {
    match error {
        SignerError::NotNamed { .. }
        | SignerError::HandedOver { .. }
        | SignerError::Refused(
            Refusal::NotSetUp | Refusal::FirstAccountPresent | Refusal::FirstEnrollmentHeld,
        ) => WalletError::NotSigner,
        other => map_signer_error(other),
    }
}

/// Why no call goes on where the signer stands at `status`; `None` where this device signs.
/// An alarm holds signing back, but never a revocation (Dispatch spec 12.2), so it holds
/// nothing back here: the signer refuses by itself what it can't do meanwhile, and
/// [`refuse_on_alarm`] the calls that lead to an approval.
fn held_back(status: SignerStatus) -> Option<SignerError> {
    let refusal = match status {
        SignerStatus::Signing | SignerStatus::Alarm => return None,
        SignerStatus::ManagedBy { install } => return Some(SignerError::NotNamed { install }),
        SignerStatus::FirstAccountPresent => Refusal::FirstAccountPresent,
        SignerStatus::FirstEnrollmentHeld => Refusal::FirstEnrollmentHeld,
        SignerStatus::RecordsBehind { version } => Refusal::RecordsBehind { version },
        SignerStatus::HandingOver { to_app } => Refusal::HandingOver { to_app },
        SignerStatus::TakingOver => Refusal::TakingOver,
        SignerStatus::Recovering { .. } | SignerStatus::RecoveryRefused { .. } => {
            Refusal::Recovering
        }
        SignerStatus::ErasedUnconfirmed { since_ms } => Refusal::ErasureUnconfirmed { since_ms },
        SignerStatus::Erased => Refusal::Erased,
        // `Enrolling`, `Erasing`, and a state these bindings don't know.
        _ => Refusal::FlowInProgress,
    };
    Some(refusal.into())
}

/// Refuse a call where this device doesn't sign for the identity, by the signer's own records:
/// nothing was sent, and no step an earlier call left unfinished went on. A signer restored in
/// place from its own backup still signs, also before the version it owes is delivered: the
/// records are its own, and a revocation goes out meanwhile (Dispatch wire 3.13).
fn check_signing(signer: &Signer) -> Result<(), WalletError> {
    if let Some(refused) = held_back(signer.status()) {
        return Err(call_error(refused));
    }
    let newest = signer.identity_doc().map_err(call_error)?;
    if newest.is_some_and(|doc| doc.body().signer == signer.install_id()) {
        Ok(())
    } else {
        // A restore whose own version isn't delivered yet: the newest one still names the
        // installation it was restored from (Dispatch wire 3.13).
        Err(call_error(Refusal::FlowInProgress.into()))
    }
}

/// Refuse to review or approve an app while the signer holds an alarm: it signs no approval
/// meanwhile, so one the user confirmed would only be kept until its hour is over (Dispatch wire
/// 3.10.1). The answer is the one the signer's periodic work gives for the alarm.
pub(crate) fn refuse_on_alarm(signer: &Signer) -> Result<(), WalletError> {
    match signer.status() {
        SignerStatus::Alarm => Err(AppError::Refused(AppRefusal::Stopped).into()),
        _ => Ok(()),
    }
}

/// Refuse the wallet's own app: revoking it would cut the wallet off for good.
pub(crate) async fn refuse_own_app(
    store: &Arc<SignerStore>,
    app_id: &[u8; 16],
) -> Result<(), WalletError> {
    if is_own_app(store, app_id).await? {
        Err(WalletError::ApprovalRefused)
    } else {
        Ok(())
    }
}

/// Whether `app_id` is the wallet's own app, installed by `WalletHost::complete_enrollment`: its
/// client records are kept under its App ID. Before that an enrollment is kept under the host's
/// reference only, which its App ID doesn't lead to.
pub(crate) async fn is_own_app(
    store: &Arc<SignerStore>,
    app_id: &[u8; 16],
) -> Result<bool, WalletError> {
    let records = StoreHandle::new(store.clone())
        .scan(&client_namespace(app_id), &[], None, 1)
        .await?;
    Ok(!records.is_empty())
}

/// Where the signer's records show the app; `None` for an App ID the identity doesn't have.
fn standing_of(signer: &Signer, app_id: &[u8; 16]) -> Result<Option<AppStanding>, SignerError> {
    let apps = signer.apps()?;
    Ok(apps
        .iter()
        .find(|app| app.app_id == *app_id)
        .map(|app| app.standing))
}

/// Whether the Dispatch or the Homeserver couldn't be reached, or the Dispatch allows
/// an unconditional retry (Dispatch spec 6.4).
fn unreached(error: &SignerError) -> bool {
    match error {
        SignerError::Homeserver(transport)
        | SignerError::Dispatch(ClientError::Transport(transport)) => matches!(
            transport,
            TransportError::Connect(_) | TransportError::Timeout | TransportError::Other(_)
        ),
        SignerError::Dispatch(
            ClientError::Dispatch { code, .. } | ClientError::BodyUnread { code, .. },
        ) => matches!(code.retry(), Retry::Yes),
        // A code the pinned client doesn't know, by its status (Dispatch wire 7.6): as
        // `unavailable` where that asks for a later try, but a `429`, which is a limit.
        SignerError::Dispatch(answer @ ClientError::UnknownCode { status, .. }) => {
            *status != 429 && answer.retry().is_some()
        }
        _ => false,
    }
}

impl WalletHost {
    /// Run `work` with the signer this store holds for the identity, where it signs
    /// ([`check_signing`]), then close it. It never creates or restores one.
    pub(crate) async fn with_signer<T: Send + 'static>(
        &self,
        keyring: IdentityKeyring,
        work: impl AsyncFnOnce(&mut Signer, &Arc<SignerStore>) -> Result<T, WalletError>,
    ) -> Result<T, WalletError> {
        let _turn = self.signer_turn().await?;
        let store = SignerStore::new(self.store.clone());
        let env = self.signer_env(keyring.public_key(), &store, paykit_protocols()?);
        let answer = match Signer::open(env, keyring).await {
            Ok(mut signer) => {
                let answer = match check_signing(&signer) {
                    Ok(()) => work(&mut signer, &store).await,
                    Err(refused) => Err(refused),
                };
                let closed = signer.close().await.map_err(call_error);
                answer.and_then(|answer| closed.map(|()| answer))
            }
            Err(error) => Err(call_error(error)),
        };
        let released = store.finish_leases().await;
        if answer.is_err() {
            // As when an enrollment or an open fails: the host learns that the records are
            // still held before it acts on the failure.
            released?;
        }
        // What an answered call did stays done if releasing the records fails. The next call
        // retries that exact release.
        answer
    }

    /// Whether the published `identity.json` names the app as removed (Dispatch spec 12.2 step
    /// 3). The signer answers a removal once the Dispatch took it, published or not.
    async fn removal_published(
        &self,
        identity: [u8; 32],
        app_id: &[u8; 16],
    ) -> Result<bool, SignerError> {
        let copy = self
            .home
            .get(identity, IDENTITY_PATH.to_owned(), None)
            .await
            .map_err(SignerError::Homeserver)?;
        Ok(copy
            .and_then(|bytes| serde_json::from_slice::<SignedDoc>(&bytes).ok())
            .and_then(|signed| IdentityDoc::verify(&signed, &identity).ok())
            .is_some_and(|doc| doc.body().removed.iter().any(|r| r.app_id == *app_id)))
    }

    /// Revoke the app, which stands at `standing`, and publish its removal (Dispatch spec 12.2
    /// steps 1 to 4). It succeeds only once the removal is published.
    ///
    /// The signer takes one step at a time, and publishes nothing before the step in progress
    /// ends. So one the user confirmed earlier and that stopped, such as another app's approval
    /// or a restore of this signer's own records, is finished first.
    async fn remove_app(
        &self,
        signer: &mut Signer,
        app_id: [u8; 16],
        standing: AppStanding,
    ) -> Result<(), SignerError> {
        let confirmed = UserConfirmed::shown_and_confirmed;
        if standing != AppStanding::Removed {
            match signer.revoke(app_id, None, confirmed()).await {
                Err(SignerError::Refused(Refusal::FlowInProgress)) => {
                    signer.resume().await?;
                    // The step in progress can have been this app's removal.
                    if standing_of(signer, &app_id)? != Some(AppStanding::Removed) {
                        signer.revoke(app_id, None, confirmed()).await?;
                    }
                }
                Ok(_) => {}
                Err(error) => return Err(error),
            }
        }
        if self.removal_published(signer.identity(), &app_id).await? {
            return Ok(());
        }
        // The signer's periodic work publishes a version that isn't published yet, and publishes
        // it again where the Homeserver lost it or went back to an older one. It answers a held
        // alarm, where `resume` alone leaves the publication waiting and says nothing.
        let ran = signer.run_due().await;
        let published = self.removal_published(signer.identity(), &app_id).await;
        if let Ok(true) = published {
            return Ok(());
        }
        ran?;
        published?;
        // The signer keeps to itself that the Homeserver didn't take this write.
        Err(SignerError::Homeserver(TransportError::Refused(
            "the removal isn't published".into(),
        )))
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
    /// `InvalidInput`, field `sign-in link`, and one whose relay isn't public HTTPS is the same,
    /// field `sign-in link relay`. `ApprovalRefused` answers a request made to
    /// another identity, the wallet's own app, scopes that are unknown or break their
    /// protocol's rules, and an App ID removed earlier. `Permanent` with the code `label_taken`
    /// answers a selling label another app of the identity holds, which
    /// `WalletFailure::taken_label` names. `NotSigner` answers a device that
    /// isn't the identity's signer, and `SignerRestoreRequired` one whose signer records are
    /// behind, or no longer read or verify: call `WalletHost::restore_own_signer`, then this
    /// again. An unfinished enrollment, a restore that takes over from another installation, a
    /// recovery, a hand-over and an erasure are refused too: an unfinished enrollment or such a
    /// restore as `RetryLater` with the code `dispatch_unavailable`, which calling this again
    /// doesn't finish. This reads the device's own
    /// records, so a take-over by another signer it hasn't seen yet passes here, and the signer
    /// refuses it at the approval, before it signs. `Recovery` with the code `stopped` answers a
    /// signer that holds an alarm, which approves nothing meanwhile, and the code
    /// `account_start_unfinished` one with an unfinished start of the account: call
    /// `WalletHost::start_account_again` with no `loss`, asking nothing, then this again.
    ///
    /// The link holds the sign-in secret: keep it out of logs. The wallet can stay open. The
    /// identity secret is handled as in `WalletHost::approve_own_enrollment`.
    pub async fn review_app(
        &self,
        identity_secret: Vec<u8>,
        link: String,
    ) -> Result<Arc<ReviewedApp>, WalletError> {
        let text = Zeroizing::new(link);
        let (keyring, link) = (own_keyring(identity_secret)?, parse_link(&text)?);
        if link
            .expected_signer()
            .is_some_and(|named| *named != keyring.public_key())
        {
            return Err(WalletError::ApprovalRefused);
        }
        self.relays.check(&text)?;
        let this = self.clone();
        crate::runtime::run(move || async move {
            this.with_signer(keyring, async |signer, store| {
                refuse_on_alarm(signer)?;
                refuse_own_app(store, &link.request().body().app_id).await?;
                let review = signer.review_link(&text).map_err(call_error)?;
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
                        grant_paths: review.grant_paths.iter().map(GrantPathView::from).collect(),
                        dispatch_origin,
                        renews: review.renews,
                    },
                    review: Arc::new(Mutex::new(Some(review))),
                    host: this.clone(),
                }))
            })
            .await
        })
        .await
    }

    /// The identity's apps, the wallet's own included, then those removed, as this device's
    /// signer records show them (Dispatch spec 3.2, 12.2). Nothing is sent.
    ///
    /// A device that doesn't sign for the identity is answered as in `WalletHost::review_app`.
    /// The wallet can stay open. The identity secret is handled as in
    /// `WalletHost::approve_own_enrollment`.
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
    /// app's Homeserver grants at once, and call this again while the standing is `Revoking`,
    /// which it stays until the new `identity.json` is published. `Revoking` is answered only
    /// when the Dispatch or the Homeserver couldn't be reached or the Dispatch allows an
    /// unconditional retry. A rate limit returns an error. Wait `retry_after_ms` when set
    /// (Dispatch spec 6.4).
    ///
    /// On `NotSigner` or `SignerRestoreRequired` (`WalletHost::apps` answers the same),
    /// leave the grants alone because even a revocation kept here may not be in force and the
    /// current signer may still list the app. If this device doesn't sign (`NotSigner`),
    /// have the user remove the app where the identity signs, and if its signer records are
    /// behind, or no longer read or verify (`SignerRestoreRequired`), call
    /// `WalletHost::restore_own_signer` first, then `WalletHost::revoke_app` again.
    ///
    /// After any other error, look the app up in `WalletHost::apps` and revoke the grants
    /// naming its `app_record_path` at once unless it is still `Listed`. This call goes on
    /// with the revocation once the cause is fixed. `Recovery` means that an alarm holds the
    /// publication back until it is dealt with, or, with the code `account_start_unfinished`,
    /// that nothing was revoked and `WalletHost::start_account_again` with no `loss` comes
    /// first. On `RetryLater` with the code `homeserver`,
    /// call this again. The write may have timed out while republishing a lost removal. If it
    /// keeps failing, check that the session may write `identity.json`.
    /// Calling it for an app whose removal is published changes nothing and answers the same,
    /// and publishes the removal again where the Homeserver lost it.
    ///
    /// The signer takes one step at a time. One the user confirmed earlier and that stopped,
    /// such as another app's approval or a restore of this signer's own records, is finished
    /// first.
    ///
    /// The wallet's own app is `ApprovalRefused` once `WalletHost::complete_enrollment`
    /// installed it: revoking it would cut the wallet off. Before that, never pass the App ID
    /// that `WalletEnrollment::begin_enrollment` answered. An App ID the identity doesn't have
    /// is `InvalidInput`, field `app id`. The wallet can stay open. The identity secret is
    /// handled as in `WalletHost::approve_own_enrollment`.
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
                let asked = standing_of(signer, &app_id)
                    .map_err(call_error)?
                    .ok_or_else(|| WalletError::invalid("app id"))?;
                let standing = match this.remove_app(signer, app_id, asked).await {
                    Ok(()) => AppStandingView::Removed,
                    Err(error) if unreached(&error) => {
                        match standing_of(signer, &app_id).map_err(call_error)? {
                            Some(kept @ AppStanding::Revoking { .. }) => kept.into(),
                            // The Dispatch took the removal, which isn't published yet.
                            Some(AppStanding::Removed) => {
                                AppStandingView::Revoking { at_dispatch: true }
                            }
                            // No revocation is kept, so no later call would finish one.
                            _ => return Err(call_error(error)),
                        }
                    }
                    // An alarm also holds back a step in progress, which is then what the signer
                    // names. The alarm is what the user must see.
                    Err(SignerError::Refused(_)) if signer.status() == SignerStatus::Alarm => {
                        return Err(AppError::Refused(AppRefusal::Stopped).into());
                    }
                    Err(error) => return Err(call_error(error)),
                };
                Ok(RevokedApp {
                    standing,
                    app_record_path: app_record_path(&app_id),
                })
            })
            .await
        })
        .await
    }
}

#[cfg(test)]
mod signer_state_tests {
    use super::*;
    use pubky_dispatch_core::http::ErrorCode;

    #[test]
    fn test_app_calls_go_on_only_where_this_device_signs() {
        for status in [SignerStatus::Signing, SignerStatus::Alarm] {
            assert!(held_back(status).is_none());
        }
        let answer = |status| held_back(status).map(call_error);
        let install = [1; 16];
        for status in [
            SignerStatus::ManagedBy { install },
            SignerStatus::FirstAccountPresent,
            SignerStatus::FirstEnrollmentHeld,
        ] {
            assert!(matches!(answer(status), Some(WalletError::NotSigner)));
        }
        assert!(matches!(
            answer(SignerStatus::RecordsBehind { version: 3 }),
            Some(WalletError::SignerRestoreRequired)
        ));
        for status in [SignerStatus::Enrolling, SignerStatus::Erasing] {
            assert!(matches!(
                answer(status),
                Some(WalletError::RetryLater { failure }) if failure.code == "dispatch_unavailable"
            ));
        }
        assert!(matches!(
            answer(SignerStatus::ErasedUnconfirmed { since_ms: 1 }),
            Some(WalletError::ApprovalRefused)
        ));
        let origin = "https://dispatch.example".to_owned();
        for status in [
            SignerStatus::Recovering {
                origin: origin.clone(),
            },
            SignerStatus::RecoveryRefused { origin },
        ] {
            assert!(matches!(
                answer(status),
                Some(WalletError::Recovery { failure }) if failure.code == "account_start_unfinished"
            ));
        }
        for status in [
            SignerStatus::HandingOver { to_app: install },
            SignerStatus::TakingOver,
            SignerStatus::Erased,
        ] {
            assert!(matches!(
                answer(status),
                Some(WalletError::Recovery { failure }) if failure.code == "stopped"
            ));
        }
    }

    #[test]
    fn test_app_calls_answer_not_signer_after_a_hand_over() {
        for error in [
            SignerError::HandedOver { install: [1; 16] },
            Refusal::NotSetUp.into(),
        ] {
            assert!(matches!(call_error(error), WalletError::NotSigner));
        }
    }

    #[test]
    fn test_app_revocation_waits_only_for_what_a_later_call_can_reach() {
        let answered = |status, code, retry_after| ClientError::Dispatch {
            status,
            code,
            message: String::new(),
            current: serde_json::Value::Null,
            known_version: None,
            retry_after,
            head_present: false,
        };
        for error in [
            SignerError::Homeserver(TransportError::Connect(String::new())),
            SignerError::Homeserver(TransportError::Timeout),
            SignerError::Dispatch(TransportError::Timeout.into()),
            SignerError::Dispatch(answered(503, ErrorCode::Unavailable, None)),
        ] {
            assert!(unreached(&error), "{error}");
        }
        for error in [
            SignerError::Homeserver(TransportError::Refused(String::new())),
            SignerError::Dispatch(ClientError::BadServiceSignature { status: 502 }),
            SignerError::Dispatch(answered(409, ErrorCode::Conflict, None)),
            SignerError::Dispatch(answered(429, ErrorCode::RateLimited, None)),
            SignerError::NotNamed { install: [1; 16] },
            Refusal::RecordsBehind { version: 3 }.into(),
            Refusal::FlowInProgress.into(),
        ] {
            assert!(!unreached(&error), "{error}");
        }

        // A code the client doesn't know, by its status (Dispatch wire 7.6).
        let unknown_code = |status, retry_after| {
            SignerError::Dispatch(ClientError::UnknownCode {
                status,
                code: "a_later_code".into(),
                retry_after,
            })
        };
        for (status, waits) in [(403, false), (409, false), (429, false), (503, true)] {
            for retry_after in [None, Some(7)] {
                assert_eq!(
                    unreached(&unknown_code(status, retry_after)),
                    waits,
                    "{status}"
                );
            }
        }
        assert!(matches!(
            call_error(unknown_code(429, Some(7))),
            WalletError::RetryLater { failure } if failure.retry_after_ms == Some(7_000)
        ));

        let limited = SignerError::Dispatch(answered(429, ErrorCode::RateLimited, Some(7)));
        assert!(!unreached(&limited));
        assert!(matches!(
            call_error(limited),
            WalletError::RetryLater { failure } if failure.retry_after_ms == Some(7_000)
        ));

        let unread = SignerError::Dispatch(ClientError::BodyUnread {
            status: 429,
            code: ErrorCode::RateLimited,
            retry_after: Some(7),
        });
        assert!(!unreached(&unread));
        assert!(matches!(
            call_error(unread),
            WalletError::OutcomeUnknown { failure } if failure.retry_after_ms == Some(7_000)
        ));
    }
}
