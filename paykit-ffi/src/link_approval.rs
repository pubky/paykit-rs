//! Approving another app from its sign-in link, by the wallet that is the identity's signer
//! (Paykit spec 3.2; Dispatch spec 12.1; Dispatch wire 3.10.1). The Dispatch signer saves each
//! step, delivers the approval and finishes one that was interrupted. Here it gets the relay's
//! HTTP client, and the host's answer to the one step the host makes itself, the Homeserver
//! grant.

use crate::{
    app_approval::{call_error, is_own_app, refuse_on_alarm, refuse_own_app},
    relay::RelayClient,
    runtime::host_call,
    self_enroll::own_keyring,
    ReviewedApp, SignerStore, WalletError, WalletHost,
};
use pubky_dispatch_client::approval::{ApprovalLink, Error as RelayError, InboxHttp};
use pubky_dispatch_signer::{
    Alert, ApprovalHost, ApprovalOutcome, CertChange, GrantOutcome, ResumedApproval, Signer,
};
use reqwest::{Method, RequestBuilder, Url};
use std::{
    sync::{Arc, PoisonError},
    time::Duration,
};
use tokio::time::Instant;

/// How long a grant may take at most. The delivery it ends has one minute for all its steps
/// (Dispatch wire 3.10.1), so the signer stops waiting before that.
const GRANT_LIMIT: Duration = Duration::from_secs(60);

/// Why a Homeserver grant isn't known to be made.
#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum GrantError {
    /// Nothing of the grant left the device. Paykit asks for it again later.
    #[error("the grant was not sent")]
    NotSent,
    /// The grant may have been made: a timeout, a lost connection or any other failure once it
    /// was sent. Paykit never asks for it again.
    #[error("the grant's outcome is unknown")]
    Unknown,
}

impl From<uniffi::UnexpectedUniFFICallbackError> for GrantError {
    fn from(_: uniffi::UnexpectedUniFFICallbackError) -> Self {
        Self::Unknown
    }
}

/// Makes the Homeserver grant of an app the user approved, with the host's Pubky client
/// (Dispatch wire 3.10.1).
#[uniffi::export(with_foreign)]
#[async_trait::async_trait]
pub trait GrantApprover: Send + Sync {
    /// Approve the Pubky grant of the sign-in `link` as the identity, for exactly
    /// `capabilities` and the client `client_id`, and return once the Homeserver confirmed it.
    ///
    /// Paykit delivered the app's approval already: send nothing else for the link. Answer
    /// `GrantError::NotSent` only when nothing left the device. Anything thrown other than a
    /// `GrantError` counts as `GrantError::Unknown`.
    ///
    /// Give the call a time limit of its own, well under a minute. Paykit waits less than a
    /// minute for it and never cancels it: a call that answers later goes on to its end, and
    /// its grant counts as `GrantError::Unknown`. Call no `WalletHost` from here. The link holds
    /// the sign-in secret: keep it out of logs.
    async fn approve_grant(
        &self,
        link: String,
        client_id: String,
        capabilities: String,
    ) -> Result<(), GrantError>;
}

/// How far the approval of an app is (Dispatch wire 3.10.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum AppApprovalOutcome {
    /// Done: the app is approved, and its grant was made.
    Completed,
    /// Saved and still to finish: `WalletHost::resume_app_approvals` goes on with it, for one
    /// hour from the user's yes. Ask the user nothing.
    Pending,
    /// The app is approved, and may or may not be connected: the outcome of its grant isn't
    /// known, and it is never asked for again. The user checks in the app, and signs in from it
    /// again if it isn't connected.
    Unconfirmed,
    /// Ended without a grant: its hour is over, the app was revoked, what the user was shown
    /// changed, another app was given its selling label meanwhile, the relay can't take the
    /// approval, or the signer raised an alarm once the approval may have been sent. The user
    /// signs in from the app again. An app that is listed by then and never joined is revoked
    /// first: `ReviewedApp::approve` refuses it until it joins.
    Dropped,
}

impl From<ApprovalOutcome> for AppApprovalOutcome {
    fn from(outcome: ApprovalOutcome) -> Self {
        match outcome {
            ApprovalOutcome::Completed => Self::Completed,
            ApprovalOutcome::Pending => Self::Pending,
            ApprovalOutcome::Unconfirmed => Self::Unconfirmed,
            ApprovalOutcome::Dropped => Self::Dropped,
        }
    }
}

/// One approval `WalletHost::resume_app_approvals` found unfinished.
#[derive(Clone, uniffi::Record)]
pub struct ResumedAppApproval {
    /// The 16-byte App ID, as in `AppReviewView::app_id`.
    pub app_id: Vec<u8>,
    /// How far the approval is now.
    pub outcome: AppApprovalOutcome,
}

impl From<ResumedApproval> for ResumedAppApproval {
    fn from(resumed: ResumedApproval) -> Self {
        Self {
            app_id: resumed.app_id.into(),
            outcome: resumed.outcome.into(),
        }
    }
}

/// What `WalletHost::resume_app_approvals` did.
#[derive(uniffi::Record)]
pub struct ResumedAppApprovals {
    /// This installation's signer ID (Dispatch spec 4.3), from its own records. Save it where it
    /// differs from the saved one: the app may have lost the answer of a restore.
    pub signer_id: Vec<u8>,
    /// The approvals it found unfinished. An `Unconfirmed` one is answered by each call until
    /// its hour is over.
    pub approvals: Vec<ResumedAppApproval>,
    /// Why the signer's periodic work stopped, if it did. It takes nothing from `approvals`, and
    /// the next call tries again.
    pub periodic_work_error: Option<WalletError>,
}

/// The relay's client and the host's grants, for one call.
struct LinkHost {
    relay: RelayClient,
    grants: Arc<dyn GrantApprover>,
}

impl InboxHttp for LinkHost {
    async fn request(&self, method: Method, url: Url) -> Result<RequestBuilder, RelayError> {
        self.relay.request(method, url).await
    }
}

impl ApprovalHost for LinkHost {
    async fn approve_grant(&self, link: &str, caps: &str) -> GrantOutcome {
        let client_id = match ApprovalLink::parse(link) {
            Ok(parsed) => parsed.auth().client_id.clone(),
            Err(_) => return GrantOutcome::NotSent,
        };
        ask_for_grant(self.grants.clone(), link.into(), client_id, caps.into()).await
    }
}

/// Have the host make the grant, in a call that nothing cancels: the signer stops waiting for
/// this at the end of the delivery's minute, and the call goes on. Its late answer is lost,
/// which leaves the grant's outcome unknown.
pub(crate) async fn ask_for_grant(
    grants: Arc<dyn GrantApprover>,
    link: String,
    client_id: String,
    capabilities: String,
) -> GrantOutcome {
    let call = async move { grants.approve_grant(link, client_id, capabilities).await };
    match host_call(Instant::now() + GRANT_LIMIT, call).await {
        Some(Ok(())) => GrantOutcome::Done,
        Some(Err(GrantError::NotSent)) => GrantOutcome::NotSent,
        Some(Err(GrantError::Unknown)) | None => GrantOutcome::Unknown,
    }
}

#[uniffi::export]
impl ReviewedApp {
    /// Approve the app the user accepted, and finish the approval: list the app in the
    /// identity's `identity.json`, deliver its approval over the link's relay, then have
    /// `grants` make its Homeserver grant (Dispatch spec 12.1; Dispatch wire 3.10.1). Call it
    /// once, when the user has seen `ReviewedApp::summary` and said yes.
    ///
    /// The yes is saved first and stands for one hour. Once the signer starts on it the review
    /// is used up, whatever the answer: a second call, also one made meanwhile, is refused with
    /// `InvalidInput` and the field `review`, and changes nothing. A call refused before that
    /// leaves the review usable: for its identity secret, from inside a host callback, behind
    /// another call that held the signer for 5 seconds, or for an alarm the signer holds, which
    /// is `Recovery` with the code `stopped`. The code `account_start_unfinished` uses it up,
    /// with nothing approved: call `WalletHost::start_account_again` with no `loss`, asking
    /// nothing, then review the link again and ask the user again.
    ///
    /// Whatever is left after the yes is for `WalletHost::resume_app_approvals`, which keeps to
    /// that hour: an approval that answered `Pending` or was interrupted, and one that ended in a
    /// `Storage` error. This call goes on when the host stops waiting for it. Where nothing was
    /// kept, or the approval ended as `Dropped`, the user reviews the link again and approves
    /// again.
    ///
    /// Approving the same link again is a new yes, which only the user gives. While the first
    /// approval is pending it starts a new hour. Within the hour it is still the same approval,
    /// with at most one grant, and the answer says how it stands. After the hour it starts a new
    /// approval.
    ///
    /// `ApprovalRefused` has several causes, which these bindings don't tell apart: what the user
    /// was shown changed since the review, the app is listed from an earlier approval and never
    /// joined, the identity has no room for another app, the secret is another identity's, or
    /// the signer is in an erasure. The host guide's "Approve an app" says what to
    /// do. An app revoked since the review is answered `Dropped`. `NotSigner` answers a device
    /// that isn't the identity's signer, where nothing is sent or changed. `Permanent` with the
    /// code `label_taken` answers a selling label that another app was given since the review,
    /// which `WalletFailure::taken_label` names.
    ///
    /// After any error but `Storage` this yes isn't kept. An approval that an earlier yes to the
    /// same link saved may still be, and goes on within its own hour.
    ///
    /// The wallet can stay open. The identity secret is handled as in
    /// `WalletHost::approve_own_enrollment`.
    pub async fn approve(
        &self,
        identity_secret: Vec<u8>,
        grants: Arc<dyn GrantApprover>,
    ) -> Result<AppApprovalOutcome, WalletError> {
        let keyring = own_keyring(identity_secret)?;
        let (host, held) = (self.host.clone(), self.review.clone());
        crate::runtime::run(move || async move {
            let relay = RelayClient::new(host.relays)?;
            let link_host = LinkHost { relay, grants };
            let take = || held.lock().unwrap_or_else(PoisonError::into_inner).take();
            let approved = host.with_signer(keyring, async |signer, store| {
                refuse_on_alarm(signer)?;
                let review = take().ok_or_else(|| WalletError::invalid("review"))?;
                refuse_own_app(store, &review.app_id).await?;
                let outcome = signer.approve_link(review, &link_host).await;
                Ok(outcome.map_err(call_error)?.into())
            });
            let approved = approved.await;
            // The host finishes that start by itself, however long it takes, and the signer dates
            // the yes by the call: a later one needs a yes of its own (Dispatch wire 3.10.1).
            if approved
                .as_ref()
                .is_err_and(|error| error.is_unfinished_start())
            {
                take();
            }
            approved
        })
        .await
    }
}

/// Renew this wallet's own certificate, for the lifetime it has, where the signer stopped renewing
/// it: two renewals in a row weren't taken up, and the wallet that calls is back (Dispatch spec
/// 3.1). Of any other app the user decides.
async fn renew_own_app(
    signer: &mut Signer,
    store: &Arc<SignerStore>,
    now_ms: u64,
) -> Result<(), WalletError> {
    let stopped: Vec<_> = signer
        .alerts()
        .iter()
        .filter_map(|alert| match alert {
            Alert::RenewalsStopped { app_id, .. } => Some(*app_id),
            _ => None,
        })
        .collect();
    for app_id in stopped {
        if !is_own_app(store, &app_id).await? {
            continue;
        }
        let mut apps = signer.apps().map_err(call_error)?.into_iter();
        let lifetime = apps
            .find(|app| app.app_id == app_id)
            .and_then(|app| app.cert)
            .map(|cert| cert.expires_at().saturating_sub(cert.issued_at()));
        let change = CertChange {
            scopes: None,
            expires_at: lifetime.map(|lifetime| now_ms.saturating_add(lifetime)),
        };
        signer.renew(app_id, change).await.map_err(call_error)?;
    }
    Ok(())
}

#[uniffi::export]
impl WalletHost {
    /// Finish the approvals `ReviewedApp::approve` left unfinished, end those whose hour is
    /// over or whose app was revoked, then do the signer's periodic work: finish a step that
    /// stopped, renew the apps' certificates, answer their key requests and publish
    /// `identity.json` again where the Homeserver lost it (Dispatch spec 3.2, 12.1; Dispatch
    /// wire 3.10.1). The wallet's own certificate is among them, also after the signer stopped
    /// renewing it because the wallet was away for long: with this call the wallet is back.
    ///
    /// Call it at the app's start and when it comes to the front, in the background: nothing on
    /// the screen waits for it. Each call reads the network, so the host guide's "Approve an app"
    /// recommends how often. It never asks the user anything, and never restores this
    /// device's signer or takes signing over.
    ///
    /// `NotSigner` answers a device that isn't the identity's signer, from its own records:
    /// nothing is sent or changed, and there is nothing to do about it. Other devices that
    /// can't sign now are answered as in `WalletHost::review_app`. A failure of one approval
    /// leaves it `Pending`, and one of the periodic work is
    /// `ResumedAppApprovals::periodic_work_error`. An error of the call itself ends all of it:
    /// `Storage`, `NotSigner`, `UpdateRequired`, `RetryLater` while an earlier step of the signer
    /// isn't finished, or `SignerRestoreRequired` where the signer's records are behind, or no
    /// longer read or verify. It gives no outcome of the approvals the call had already
    /// finished, and does no periodic work. After `Storage` or `RetryLater` the next call goes
    /// on. On `SignerRestoreRequired` the wallet calls `WalletHost::restore_own_signer` by
    /// itself and then this again.
    ///
    /// The wallet can stay open. The identity secret is handled as in
    /// `WalletHost::approve_own_enrollment`.
    pub async fn resume_app_approvals(
        &self,
        identity_secret: Vec<u8>,
        grants: Arc<dyn GrantApprover>,
    ) -> Result<ResumedAppApprovals, WalletError> {
        let keyring = own_keyring(identity_secret)?;
        let this = self.clone();
        crate::runtime::run(move || async move {
            let relay = RelayClient::new(this.relays)?;
            let link_host = LinkHost { relay, grants };
            this.with_signer(keyring, async |signer, store| {
                let resumed = signer.resume_approvals(&link_host).await;
                let resumed = resumed.map_err(call_error)?;
                let work = match resumed.due {
                    Ok(_) => renew_own_app(signer, store, this.clock.now_ms()).await,
                    Err(error) => Err(call_error(error)),
                };
                Ok(ResumedAppApprovals {
                    signer_id: signer.install_id().into(),
                    approvals: resumed.approvals.into_iter().map(Into::into).collect(),
                    periodic_work_error: work.err(),
                })
            })
            .await
        })
        .await
    }
}
