//! Another app's request to join the identity, the identity's apps and their revocation, by
//! the wallet that is its signer (Paykit spec 3.1, 3.2; Dispatch spec 12.1, 12.2).

use super::{
    method::Account,
    storage::DeviceStore,
    wallet::{host, run},
};
use crate::{
    fixture_relay::sign_in_url, read_app_request, self_enroll::map_signer_error, AppPermission,
    AppReviewView, AppScope, AppStandingView, GrantPathView, NativeWallet, PathAccessKind,
    SelfEnrollmentApproval, StorageError, StoreEntry, StoreWrite, TakenLabel, WalletEnrollment,
    WalletError, WalletHost, WalletStore,
};
use pubky_dispatch_client::{
    app::HomeserverWriter,
    approval::ApprovalLink,
    testing::TestIdentity,
    transport::{BoxFuture, TransportError},
};
use pubky_dispatch_core::{
    enc::b64,
    keys::{AppKeys, IdentityKey},
    labels,
    records::{
        app_record_path, AppRequest, AppRequestBody, ApprovalClaim, AuthRequest, IdentityDoc,
        IDENTITY_PATH,
    },
};
use pubky_dispatch_harness::{parties::Asking, Backend, World};
use pubky_dispatch_signer::{ApprovedRequest, Refusal, SignerError, UserConfirmed};
use std::{
    error::Error,
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

pub(super) mod by_link;
mod stored_signer;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// The scopes of an app that receives payments under one label, with those they require.
const LABELLED: &[&str] = &[
    "paykit_request:books",
    "paykit_settlements",
    "paykit_contacts",
];

/// The sign-in link of `auth` carrying `signed`, to `signer` if one is named, proposing
/// `origin` if one is given (Dispatch wire 3.10.1).
fn link(
    auth: &AuthRequest,
    signed: &[u8],
    signer: Option<&IdentityKey>,
    origin: Option<&str>,
) -> TestResult<String> {
    let mut grant = sign_in_url("https://relay.example/inbox/", auth);
    if let Some(signer) = signer {
        grant.push_str(&format!("&spk={}", signer.id()));
    }
    Ok(ApprovalLink::attach(&grant, signed, origin).map_err(|_| "the link doesn't build")?)
}

/// The request of the identity's app `name` for `scopes`; `sign_in` tells its sign-ins apart.
fn asking(
    world: &World,
    id: &TestIdentity,
    name: &str,
    scopes: &[&str],
    sign_in: u8,
) -> TestResult<Asking> {
    let keys = world.app_keys(id, name)?;
    Ok(Asking::for_scopes_with_paths(
        keys,
        scopes,
        &[],
        [sign_in; 32],
    )?)
}

/// The request of the identity's shop `name`, which receives payments under a label of that name.
pub(super) fn shop(
    world: &World,
    id: &TestIdentity,
    name: &str,
    sign_in: u8,
) -> TestResult<Asking> {
    let label = format!("paykit_request:{name}");
    let scopes = [&label, "paykit_settlements", "paykit_contacts"];
    asking(world, id, name, &scopes, sign_in)
}

/// The link of a request, naming no identity and proposing no origin.
pub(super) fn asking_link(asking: &Asking) -> TestResult<String> {
    let signed = serde_json::to_vec(asking.request.signed())?;
    link(&asking.auth, &signed, None, None)
}

/// Approve the request with the signer the wallet holds.
async fn approve(
    world: &World,
    host: &WalletHost,
    id: &TestIdentity,
    asking: &Asking,
) -> TestResult<ApprovedRequest> {
    let (request, auth) = (asking.request.signed().clone(), asking.auth.clone());
    Ok(host
        .with_signer(world.keyring(id)?, async |signer, _| {
            let refused = |_| WalletError::ApprovalRefused;
            let review = signer.review(&request, &auth).map_err(refused)?;
            signer.approve(review).await.map_err(refused)
        })
        .await?)
}

const ORIGIN: &str = "https://own-signer.payments.test";

/// A wallet's own enrollment request, waiting for its approval.
struct OwnRequest {
    enrollment: Arc<WalletEnrollment>,
    auth: AuthRequest,
    signed: Vec<u8>,
}

impl OwnRequest {
    const REFERENCE: [u8; 16] = [42; 16];

    async fn prepare(root: &Path) -> TestResult<Self> {
        let enrollment = WalletEnrollment::new(Arc::new(DeviceStore::open(root)));
        let info = enrollment
            .begin_enrollment(Self::REFERENCE.into(), super::paying())
            .await?;
        let auth = AuthRequest {
            client_id: "wallet.example".into(),
            client_key: [7; 32],
            caps: info.capabilities,
            secret: [13; 32],
        };
        let request = enrollment
            .prepare_enrollment(
                Self::REFERENCE.into(),
                auth.client_id.clone(),
                auth.client_key.into(),
                auth.caps.clone(),
                auth.secret.into(),
                super::paying(),
            )
            .await?;
        Ok(Self {
            enrollment,
            auth,
            signed: request.signed_request,
        })
    }

    async fn approve(
        &self,
        host: &WalletHost,
        id: &TestIdentity,
    ) -> Result<SelfEnrollmentApproval, WalletError> {
        host.approve_own_enrollment(
            id.key().secret_bytes().into(),
            ORIGIN.into(),
            self.signed.clone(),
            self.auth.client_id.clone(),
            self.auth.client_key.into(),
            self.auth.caps.clone(),
            self.auth.secret.into(),
        )
        .await
    }
}

/// An identity whose own wallet, open, is its signer on this device.
struct OwnSigner {
    id: TestIdentity,
    host: Arc<WalletHost>,
    wallet: Arc<NativeWallet>,
    /// The link of the wallet's own enrollment request.
    own_link: String,
}

impl OwnSigner {
    async fn start(world: &World, root: &Path) -> TestResult<Self> {
        let id = world.identity("own-signer")?;
        world.add_dispatch(ORIGIN, &[&id]).await?;
        let account = Arc::new(Account::open(root, world.clock().clone()));
        let host = host(world, root, account);
        let request = OwnRequest::prepare(root).await?;
        let own_link = link(&request.auth, &request.signed, None, None)?;
        let approved = request.approve(&host, &id).await?;
        let reference: Vec<u8> = OwnRequest::REFERENCE.into();
        request
            .enrollment
            .accept_approval(reference.clone(), approved.identity, approved.claim)
            .await?;
        let wallet = host.complete_enrollment(reference).await?;
        Ok(Self {
            id,
            host,
            wallet,
            own_link,
        })
    }

    fn secret(&self) -> Vec<u8> {
        self.id.key().secret_bytes().into()
    }

    async fn review(&self, link: &str) -> Result<AppReviewView, WalletError> {
        let reviewed = self.host.review_app(self.secret(), link.into()).await?;
        Ok(reviewed.summary())
    }

    async fn standing(&self, app_id: &[u8]) -> Result<Option<AppStandingView>, WalletError> {
        let apps = self.host.apps(self.secret()).await?;
        Ok(apps
            .iter()
            .find(|app| app.app_id == app_id)
            .map(|app| app.standing))
    }
}

async fn review_shows_the_request(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let own = OwnSigner::start(world, root.path()).await?;
    let sent = world.requests_sent();

    let books = asking(world, &own.id, "books", LABELLED, 21)?;
    let signed = serde_json::to_vec(books.request.signed())?;
    let proposed = Some("https://elsewhere.payments.test");
    let review = own
        .review(&link(&books.auth, &signed, Some(own.id.key()), proposed)?)
        .await?;
    assert_eq!(review.app_id, books.keys.app_id_bytes());
    assert_eq!(review.client_id, books.auth.client_id);
    assert_eq!(
        review.scopes,
        [
            AppScope::RequestLabel {
                label: "books".into()
            },
            AppScope::Settlements,
            AppScope::Contacts
        ]
    );
    assert_eq!(
        review.permissions,
        [AppPermission::ListsRead, AppPermission::ReplyAdd]
    );
    assert_eq!(review.capabilities, books.auth.caps);
    assert!(review.grant_paths.is_empty());
    // The identity's own Dispatch, not the one the link proposes.
    assert_eq!(review.dispatch_origin, ORIGIN);
    assert!(!review.renews);

    // An app that asks to pay, by itself too.
    let spending = [
        "paykit_pay",
        "paykit_allowance",
        "paykit_allowance_execute",
        "paykit_contacts",
    ];
    let payer = asking(world, &own.id, "payer", &spending, 22)?;
    let review = own.review(&asking_link(&payer)?).await?;
    assert_eq!(
        review.scopes,
        [
            AppScope::Pay,
            AppScope::Allowance,
            AppScope::AllowanceExecute,
            AppScope::Contacts
        ]
    );
    assert_eq!(
        review.permissions,
        [
            AppPermission::ClaimsRead,
            AppPermission::ClaimsWrite,
            AppPermission::ListsRead,
            AppPermission::ReplyAdd
        ]
    );

    // An app that asks for further paths: each is shown with its access, in its order. No
    // protocol here explains one.
    let keys = world.app_keys(&own.id, "wallet")?;
    let record = app_record_path(&keys.app_id_bytes());
    let mut auth = books.auth.clone();
    auth.caps = format!("{record}:rw,{}", super::FURTHER_PATHS);
    let scopes = vec!["paykit_contacts".to_owned()];
    let request = AppRequest::sign(&keys, AppRequestBody::new(&keys, scopes, &auth))?;
    let signed = serde_json::to_vec(request.signed())?;
    let review = own.review(&link(&auth, &signed, None, None)?).await?;
    assert_eq!(review.capabilities, auth.caps);
    let (edited, read) = (PathAccessKind::ReadWrite, PathAccessKind::Read);
    let shown = [
        ("/pub/pubky.app/profile.json", edited),
        ("/pub/pubky.app/blobs/", edited),
        ("/pub/pubky.app/files/", edited),
        ("/pub/social/v1/profile.json", edited),
        ("/pub/social/v1/files/", edited),
        ("/priv/social/v1/_migrated.json", read),
        ("/pub/paykit/", edited),
    ]
    .map(|(path, access)| GrantPathView {
        path: path.into(),
        access,
        purpose: None,
    });
    assert!(review.grant_paths == shown);

    // The folder of each role it asks for is shown with what it is for (Paykit spec 3.4).
    let scopes: Vec<String> = [&["paykit_pay"][..], LABELLED]
        .concat()
        .iter()
        .map(ToString::to_string)
        .collect();
    let mut auth = books.auth.clone();
    auth.caps =
        paykit_sdk::RequestedScopes::new(scopes.clone(), vec![]).capabilities(&keys.app_id_bytes());
    let request = AppRequest::sign(&keys, AppRequestBody::new(&keys, scopes, &auth))?;
    let signed = serde_json::to_vec(request.signed())?;
    let review = own.review(&link(&auth, &signed, None, None)?).await?;
    let shown = [
        (
            "/priv/paykit/v1/payer/",
            "Keep the history of payments you made",
        ),
        (
            "/priv/paykit/v1/payee/labels/books/",
            "Keep the history of payments received through this app",
        ),
        (
            "/priv/paykit/v1/settlements/",
            "Keep track of which payments were credited",
        ),
    ]
    .map(|(path, purpose)| GrantPathView {
        path: path.into(),
        access: edited,
        purpose: Some(purpose.into()),
    });
    assert!(review.grant_paths == shown);

    // Nothing was sent, and no app is listed but the wallet's own.
    assert_eq!(world.requests_sent(), sent);
    let apps = own.host.apps(own.secret()).await?;
    assert_eq!(apps.len(), 1);
    assert_eq!(apps[0].app_id, own.wallet.app_id().await?);
    Ok(())
}

async fn review_refuses(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let own = OwnSigner::start(world, root.path()).await?;
    let refused =
        async |link: &str| matches!(own.review(link).await, Err(WalletError::ApprovalRefused));

    // A request made to another identity.
    let books = asking(world, &own.id, "books", LABELLED, 21)?;
    let signed = serde_json::to_vec(books.request.signed())?;
    let other = world.identity("other")?;
    assert!(refused(&link(&books.auth, &signed, Some(other.key()), None)?).await);
    // The wallet's own request.
    assert!(refused(&own.own_link).await);
    // A scope no protocol of this signer knows; one of Paykit's without those it requires.
    for (scopes, sign_in) in [(["notes"], 22), (["paykit_pay"], 23)] {
        let asking = asking(world, &own.id, "books", &scopes, sign_in)?;
        assert!(refused(&asking_link(&asking)?).await);
    }
    // A grant for another app's record, which the app signed in its request.
    let foreign = world.app_keys(&own.id, "foreign")?.app_id_bytes();
    let mut auth = books.auth.clone();
    auth.caps = format!("{}:rw", app_record_path(&foreign));
    let scopes = books.request.body().scopes.clone();
    let request = AppRequestBody::new(&books.keys, scopes, &auth).to_json()?;
    let signed_so = books.keys.sign_doc(labels::sig::APP_REQUEST, &[], request);
    let foreign_record = link(&auth, &serde_json::to_vec(&signed_so)?, None, None)?;
    read_app_request(foreign_record.clone())?;
    assert!(refused(&foreign_record).await);
    // A link with no app request, and one whose capabilities aren't the signed ones.
    let whole = asking_link(&books)?;
    let without = whole.split("&x-pubky-dispatch").next().unwrap_or_default();
    let changed = whole.replace(":rw", ":r");
    for link in ["", without, changed.as_str()] {
        assert!(matches!(
            own.review(link).await,
            Err(WalletError::InvalidInput { field }) if field == "sign-in link"
        ));
    }
    assert!(matches!(
        own.host.review_app(vec![1; 31], whole.clone()).await,
        Err(WalletError::InvalidInput { field }) if field == "identity secret"
    ));
    // The request itself is fine.
    own.review(&whole).await?;
    Ok(())
}

async fn revocation_with_the_wallet_open(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let own = OwnSigner::start(world, root.path()).await?;
    let own_app = own.wallet.app_id().await?;
    let books = asking(world, &own.id, "books", LABELLED, 21)?;
    let app_id = books.keys.app_id_bytes();
    approve(world, &own.host, &own.id, &books).await?;

    // The wallet is open: nothing else gets its namespace.
    assert!(matches!(
        own.host.load(own_app.clone()).await,
        Err(WalletError::Storage {
            failure: StorageError::InUse
        })
    ));
    own.wallet.receive_and_look_up().await?;
    let apps = own.host.apps(own.secret()).await?;
    let listed = apps.iter().find(|app| app.app_id == app_id).unwrap();
    assert_eq!(listed.standing, AppStandingView::Listed);
    assert_eq!(listed.scopes.as_ref().map(Vec::len), Some(LABELLED.len()));
    assert!(listed.expires_at_ms.is_some_and(|at| at > world.now_ms()));
    // The same app asking again: its certificate would be renewed.
    let again = asking(world, &own.id, "books", LABELLED, 24)?;
    assert!(own.review(&asking_link(&again)?).await?.renews);

    // What can't be revoked: the wallet itself, and an app the identity doesn't have.
    assert!(matches!(
        own.host.revoke_app(own.secret(), own_app.clone()).await,
        Err(WalletError::ApprovalRefused)
    ));
    for app_id in [vec![9; 16], vec![9; 15]] {
        assert!(matches!(
            own.host.revoke_app(own.secret(), app_id).await,
            Err(WalletError::InvalidInput { field }) if field == "app id"
        ));
    }
    assert_eq!(own.standing(&app_id).await?, Some(AppStandingView::Listed));

    // The Dispatch isn't reached: the revocation is kept, and the grants are already owed.
    world.unreachable("POST", "/revoke");
    let kept = own.host.revoke_app(own.secret(), app_id.into()).await?;
    assert_eq!(
        kept.standing,
        AppStandingView::Revoking { at_dispatch: false }
    );
    assert_eq!(kept.app_record_path, app_record_path(&app_id));
    // The same call finishes it, and answers the same once it is done.
    for _ in 0..2 {
        let done = own.host.revoke_app(own.secret(), app_id.into()).await?;
        assert_eq!(done.standing, AppStandingView::Removed);
        assert_eq!(done.app_record_path, app_record_path(&app_id));
    }
    assert_eq!(own.standing(&app_id).await?, Some(AppStandingView::Removed));
    // Its App ID is never approved again.
    assert!(matches!(
        own.review(&asking_link(&again)?).await,
        Err(WalletError::ApprovalRefused)
    ));

    // The wallet is still listed, and still works.
    assert_eq!(own.standing(&own_app).await?, Some(AppStandingView::Listed));
    own.wallet.receive_and_look_up().await?;
    Ok(())
}

/// A Homeserver that reads as before and fails each write of `identity.json`.
struct Unpublished {
    files: Arc<dyn HomeserverWriter>,
    failure: TransportError,
}

impl HomeserverWriter for Unpublished {
    fn put(
        &self,
        identity: [u8; 32],
        path: String,
        bytes: Vec<u8>,
    ) -> BoxFuture<'_, Result<(), TransportError>> {
        if path == IDENTITY_PATH {
            let failure = self.failure.clone();
            return Box::pin(async move { Err(failure) });
        }
        self.files.put(identity, path, bytes)
    }

    fn delete(
        &self,
        identity: [u8; 32],
        path: String,
    ) -> BoxFuture<'_, Result<(), TransportError>> {
        self.files.delete(identity, path)
    }
}

/// `host` on the same records, where publishing `identity.json` fails as `failure`.
fn unpublished(host: &WalletHost, failure: TransportError) -> WalletHost {
    let mut unpublished = host.clone();
    unpublished.writer = Arc::new(Unpublished {
        files: host.writer.clone(),
        failure,
    });
    unpublished
}

/// A store that takes one commit and fails the later ones, as when the app is killed after it.
struct OneCommit {
    store: Arc<dyn WalletStore>,
    taken: AtomicBool,
}

impl WalletStore for OneCommit {
    fn get(&self, namespace: String, key: Vec<u8>) -> Result<Option<Vec<u8>>, StorageError> {
        self.store.get(namespace, key)
    }

    fn scan(
        &self,
        namespace: String,
        prefix: Vec<u8>,
        after: Option<Vec<u8>>,
        limit: u32,
    ) -> Result<Vec<StoreEntry>, StorageError> {
        self.store.scan(namespace, prefix, after, limit)
    }

    fn acquire(&self, namespace: String, owner: Vec<u8>) -> Result<bool, StorageError> {
        self.store.acquire(namespace, owner)
    }

    fn release(&self, namespace: String, owner: Vec<u8>) -> Result<(), StorageError> {
        self.store.release(namespace, owner)
    }

    fn commit_if(
        &self,
        namespace: String,
        owner: Vec<u8>,
        writes: Vec<StoreWrite>,
    ) -> Result<bool, StorageError> {
        if self.taken.swap(true, Ordering::SeqCst) {
            return Err(StorageError::Unavailable);
        }
        self.store.commit_if(namespace, owner, writes)
    }
}

async fn request_hash_is_the_approved_one(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let own = OwnSigner::start(world, root.path()).await?;
    let books = asking(world, &own.id, "books", LABELLED, 21)?;
    let again = asking(world, &own.id, "books", LABELLED, 22)?;
    let hash = read_app_request(asking_link(&books)?)?.request_hash;
    let approved = approve(world, &own.host, &own.id, &books).await?;
    // The claim is what the app receives, and it accepts it for this request only.
    let claim = ApprovalClaim::from_plaintext(&approved.claim)?;
    let approval: serde_json::Value =
        serde_json::from_slice(claim.verify(&own.id.public(), &books.auth)?)?;
    assert_eq!(approval["request"], b64(&hash));
    // Another request of the same app is told apart.
    let other = read_app_request(asking_link(&again)?)?;
    assert_eq!(other.app_id, books.keys.app_id_bytes());
    assert_ne!(other.request_hash, hash);
    Ok(())
}

async fn removed_once_published(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let own = OwnSigner::start(world, root.path()).await?;
    let revoking = AppStandingView::Revoking { at_dispatch: true };

    // The version removing the app doesn't reach the Dispatch: the same call delivers it later.
    let books = asking(world, &own.id, "books", LABELLED, 21)?;
    let app_id = books.keys.app_id_bytes();
    approve(world, &own.host, &own.id, &books).await?;
    world.unreachable("PUT", "/identity");
    let kept = own.host.revoke_app(own.secret(), app_id.into()).await?;
    assert_eq!(kept.standing, revoking);
    assert_eq!(own.standing(&app_id).await?, Some(revoking));
    let done = own.host.revoke_app(own.secret(), app_id.into()).await?;
    assert_eq!(done.standing, AppStandingView::Removed);

    // The Dispatch takes the removal and the Homeserver isn't reached: not removed yet.
    let films = asking(world, &own.id, "films", LABELLED, 22)?;
    let app_id = films.keys.app_id_bytes();
    approve(world, &own.host, &own.id, &films).await?;
    let away = unpublished(&own.host, TransportError::Connect("away".into()));
    for _ in 0..2 {
        let kept = away.revoke_app(own.secret(), app_id.into()).await?;
        assert_eq!(kept.standing, revoking);
    }
    // A Homeserver that refuses the write: the failure itself is answered, though the
    // revocation is kept.
    let refusing = unpublished(&own.host, TransportError::Refused("refused".into()));
    assert!(matches!(
        refusing.revoke_app(own.secret(), app_id.into()).await,
        Err(WalletError::RetryLater { failure }) if failure.code == "homeserver"
    ));
    let done = own.host.revoke_app(own.secret(), app_id.into()).await?;
    assert_eq!(done.standing, AppStandingView::Removed);
    Ok(())
}

/// A removal the Homeserver lost after it was published is published again.
async fn removal_published_again(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let own = OwnSigner::start(world, root.path()).await?;
    let books = asking(world, &own.id, "books", LABELLED, 21)?;
    let app_id = books.keys.app_id_bytes();
    approve(world, &own.host, &own.id, &books).await?;
    let (files, identity) = (world.files(), own.id.public());
    let listing = files.file(identity, IDENTITY_PATH).ok_or("no identity")?;
    let done = own.host.revoke_app(own.secret(), app_id.into()).await?;
    assert_eq!(done.standing, AppStandingView::Removed);
    let removing = files.file(identity, IDENTITY_PATH);
    assert_ne!(removing.as_ref(), Some(&listing));

    // The Homeserver goes back to the version that lists the app. While it takes no write, the
    // host learns where the failure is instead of being told to call again.
    files.put(identity, IDENTITY_PATH, listing);
    let refusing = unpublished(&own.host, TransportError::Refused("refused".into()));
    assert!(matches!(
        refusing.revoke_app(own.secret(), app_id.into()).await,
        Err(WalletError::RetryLater { failure }) if failure.code == "homeserver"
    ));
    let done = own.host.revoke_app(own.secret(), app_id.into()).await?;
    assert_eq!(done.standing, AppStandingView::Removed);
    assert_eq!(files.file(identity, IDENTITY_PATH), removing);
    Ok(())
}

/// An alarm that holds the publication of a removal back is answered at every call.
async fn alarm_over_an_unpublished_removal(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let own = OwnSigner::start(world, root.path()).await?;
    let books = asking(world, &own.id, "books", LABELLED, 21)?;
    let app_id = books.keys.app_id_bytes();
    approve(world, &own.host, &own.id, &books).await?;
    let away = unpublished(&own.host, TransportError::Connect("away".into()));
    let kept = away.revoke_app(own.secret(), app_id.into()).await?;
    assert_eq!(
        kept.standing,
        AppStandingView::Revoking { at_dispatch: true }
    );

    // The Homeserver shows another document at the version that removes the app.
    let (files, identity) = (world.files(), own.id.public());
    let published = files.identity_doc(&identity).ok_or("no identity")?;
    let mut body = published.body().clone();
    body.version += 1;
    files.publish(&IdentityDoc::sign(own.id.key(), body)?)?;
    let alarmed = async || {
        matches!(
            own.host.revoke_app(own.secret(), app_id.into()).await,
            Err(WalletError::Recovery { failure }) if failure.code == "stopped"
        )
    };
    assert!(alarmed().await);
    // The error doesn't name the path of the app's grants, which the host revokes all the same.
    let apps = own.host.apps(own.secret()).await?;
    let removed = apps.iter().find(|app| app.app_id == app_id).unwrap();
    assert_eq!(removed.standing, AppStandingView::Removed);
    assert_eq!(removed.app_record_path, app_record_path(&app_id));
    // The other document is gone, and the alarm is still held.
    files.publish(&published)?;
    for _ in 0..2 {
        assert!(alarmed().await);
    }
    // A restore is refused while the alarm is held, so it is no way around it.
    assert!(own.host.take_over_signing(own.secret()).await.is_err());
    assert!(alarmed().await);
    Ok(())
}

/// Restore `host`'s signer in place from its own backup. The restore calls of `WalletHost`
/// do this only where the records are behind; a test takes the same steps directly.
async fn restore_in_place(
    world: &World,
    host: &WalletHost,
    id: &TestIdentity,
) -> Result<(), WalletError> {
    let keyring = world.keyring(id).expect("the identity's keyring");
    host.with_signer(keyring, async |signer, _| {
        let confirmed = UserConfirmed::shown_and_confirmed();
        signer.restore(confirmed).await.map_err(map_signer_error)?;
        signer.resume().await.map_err(map_signer_error)
    })
    .await
}

/// An alarm raised while a restore in place is unfinished is what the host gets, also where the
/// signer names the unfinished step first.
async fn alarm_over_a_step_in_the_way(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let own = OwnSigner::start(world, root.path()).await?;
    let books = asking(world, &own.id, "books", LABELLED, 21)?;
    let app_id = books.keys.app_id_bytes();
    approve(world, &own.host, &own.id, &books).await?;

    // The restore takes the backup's records, and stops before it signs the version it owes.
    let mut cut_off = WalletHost::clone(&own.host);
    cut_off.store = Arc::new(OneCommit {
        store: own.host.store.clone(),
        taken: AtomicBool::new(false),
    });
    assert!(restore_in_place(world, &cut_off, &own.id).await.is_err());

    // The Homeserver then shows another document at the version it restored.
    let files = world.files();
    let published = files.identity_doc(&own.id.public()).ok_or("no identity")?;
    let mut body = published.body().clone();
    body.record_max_age = Some(86_400);
    files.publish(&IdentityDoc::sign(own.id.key(), body)?)?;
    let alarmed = async || {
        matches!(
            own.host.revoke_app(own.secret(), app_id.into()).await,
            Err(WalletError::Recovery { failure }) if failure.code == "stopped"
        )
    };
    assert!(alarmed().await);
    // That document is gone and the alarm is still held. The signer now names the restore.
    files.publish(&published)?;
    let named = own
        .host
        .with_signer(world.keyring(&own.id)?, async |signer, _| {
            Ok(signer.complete_removals().await.err())
        })
        .await?;
    assert!(matches!(
        named,
        Some(SignerError::Refused(Refusal::FlowInProgress))
    ));
    assert!(alarmed().await);
    Ok(())
}

async fn revocation_finishes_a_step_in_its_way(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let own = OwnSigner::start(world, root.path()).await?;
    let books = asking(world, &own.id, "books", LABELLED, 21)?;
    let app_id = books.keys.app_id_bytes();
    approve(world, &own.host, &own.id, &books).await?;
    // Another app's approval is cut off before its version reaches the Dispatch.
    let films = shop(world, &own.id, "films", 22)?;
    world.unreachable("PUT", "/identity");
    assert!(approve(world, &own.host, &own.id, &films).await.is_err());

    // The signer finishes what the user confirmed before, then removes the app.
    let done = own.host.revoke_app(own.secret(), app_id.into()).await?;
    assert_eq!(done.standing, AppStandingView::Removed);
    let films = films.keys.app_id_bytes();
    assert_eq!(own.standing(&films).await?, Some(AppStandingView::Listed));

    // So it does with a restore of its own records, which still sign for the identity.
    world.unreachable("PUT", "/identity");
    assert!(restore_in_place(world, &own.host, &own.id).await.is_err());
    assert_eq!(own.standing(&films).await?, Some(AppStandingView::Listed));
    let done = own.host.revoke_app(own.secret(), films.into()).await?;
    assert_eq!(done.standing, AppStandingView::Removed);
    Ok(())
}

async fn unfinished_take_over_goes_no_further(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let own = OwnSigner::start(world, root.path()).await?;
    let books = asking(world, &own.id, "books", LABELLED, 21)?;
    let app_id = books.keys.app_id_bytes();
    approve(world, &own.host, &own.id, &books).await?;
    let link = asking_link(&asking(world, &own.id, "books", LABELLED, 24)?)?;

    // Another device takes over, and its first version doesn't reach the Dispatch.
    let other_root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(other_root.path(), world.clock().clone()));
    let other = host(world, other_root.path(), account);
    world.unreachable("PUT", "/identity");
    assert!(other.take_over_signing(own.secret()).await.is_err());

    // No call finishes the take-over, and nothing is sent.
    let sent = world.requests_sent();
    let unfinished = |error: Option<WalletError>| {
        matches!(
            error,
            Some(WalletError::RetryLater { failure }) if failure.code == "dispatch_unavailable"
        )
    };
    assert!(unfinished(
        other.revoke_app(own.secret(), app_id.into()).await.err()
    ));
    assert!(unfinished(other.review_app(own.secret(), link).await.err()));
    assert!(unfinished(other.apps(own.secret()).await.err()));
    assert_eq!(world.requests_sent(), sent);

    // The call that started it does.
    other.take_over_signing(own.secret()).await?;
    let done = other.revoke_app(own.secret(), app_id.into()).await?;
    assert_eq!(done.standing, AppStandingView::Removed);
    Ok(())
}

async fn failed_release_is_answered(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let own = OwnSigner::start(world, root.path()).await?;
    let hold = root.path().join("hold-release");
    let unavailable = |answer: Result<(), WalletError>| {
        matches!(
            answer,
            Err(WalletError::Storage {
                failure: StorageError::Unavailable
            })
        )
    };

    // What a call answered stays answered, and the next call retries the release.
    std::fs::write(&hold, [])?;
    assert_eq!(own.host.apps(own.secret()).await?.len(), 1);
    std::fs::remove_file(&hold)?;
    assert_eq!(own.host.apps(own.secret()).await?.len(), 1);
    // A failed call answers that its records are still held.
    std::fs::write(&hold, [])?;
    let unknown = own.host.revoke_app(own.secret(), vec![9; 16]).await;
    assert!(unavailable(unknown.map(drop)));
    std::fs::remove_file(&hold)?;
    assert!(matches!(
        own.host.revoke_app(own.secret(), vec![9; 16]).await,
        Err(WalletError::InvalidInput { field }) if field == "app id"
    ));
    Ok(())
}

/// Whether each call answers that `host`'s device isn't the identity's signer.
async fn not_signer(host: &WalletHost, secret: &[u8], link: &str, app_id: [u8; 16]) -> bool {
    matches!(
        host.revoke_app(secret.into(), app_id.into()).await,
        Err(WalletError::NotSigner)
    ) && matches!(
        host.review_app(secret.into(), link.into()).await,
        Err(WalletError::NotSigner)
    ) && matches!(host.apps(secret.into()).await, Err(WalletError::NotSigner))
}

async fn only_the_signer_answers(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let own = OwnSigner::start(world, root.path()).await?;
    let books = asking(world, &own.id, "books", LABELLED, 21)?;
    let app_id = books.keys.app_id_bytes();
    approve(world, &own.host, &own.id, &books).await?;
    let again = asking_link(&asking(world, &own.id, "books", LABELLED, 24)?)?;

    // A device that never signed for the identity: nothing is sent, and no signer is made,
    // since the calls after the first one answer the same.
    let other_root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(other_root.path(), world.clock().clone()));
    let other = host(world, other_root.path(), account);
    let sent = world.requests_sent();
    assert!(not_signer(&other, &own.secret(), &again, app_id).await);
    assert_eq!(world.requests_sent(), sent);

    // It asks for its own approval, and finds the identity's account already there.
    let request = OwnRequest::prepare(other_root.path()).await?;
    assert!(matches!(
        request.approve(&other, &own.id).await,
        Err(WalletError::SignerRestoreRequired)
    ));
    let sent = world.requests_sent();
    assert!(not_signer(&other, &own.secret(), &again, app_id).await);
    assert_eq!(world.requests_sent(), sent);

    // It takes over: from then on it answers, and the first device doesn't.
    other.take_over_signing(own.secret()).await?;
    assert!(not_signer(&own.host, &own.secret(), &again, app_id).await);
    assert!(
        other
            .review_app(own.secret(), again)
            .await?
            .summary()
            .renews
    );
    let apps = other.apps(own.secret()).await?;
    let listed = apps.iter().find(|app| app.app_id == app_id).unwrap();
    assert_eq!(listed.standing, AppStandingView::Listed);
    Ok(())
}

#[test]
fn test_app_approval_review_shows_the_request() {
    run(Backend::Scripted, review_shows_the_request);
}

#[test]
fn test_app_approval_review_refuses_what_the_protocol_refuses() {
    run(Backend::Scripted, review_refuses);
}

#[test]
fn test_app_approval_lists_and_revokes_with_the_wallet_open() {
    run(Backend::Scripted, revocation_with_the_wallet_open);
}

#[test]
fn test_app_approval_answers_only_on_the_identity_signer() {
    run(Backend::Scripted, only_the_signer_answers);
}

#[test]
fn test_app_revocation_is_done_once_its_removal_is_published() {
    run(Backend::Scripted, removed_once_published);
}

#[test]
fn test_app_revocation_publishes_a_lost_removal_again() {
    run(Backend::Scripted, removal_published_again);
}

#[test]
fn test_app_revocation_answers_an_alarm_over_its_publication() {
    run(Backend::Scripted, alarm_over_an_unpublished_removal);
}

#[test]
fn test_app_revocation_answers_an_alarm_over_a_step_in_its_way() {
    run(Backend::Scripted, alarm_over_a_step_in_the_way);
}

#[test]
fn test_app_revocation_finishes_a_step_in_its_way() {
    run(Backend::Scripted, revocation_finishes_a_step_in_its_way);
}

#[test]
fn test_app_approval_refuses_during_an_unfinished_take_over() {
    run(Backend::Scripted, unfinished_take_over_goes_no_further);
}

#[test]
fn test_app_approval_answers_a_failed_release() {
    run(Backend::Scripted, failed_release_is_answered);
}

#[test]
fn test_app_request_hash_is_the_one_its_approval_names() {
    run(Backend::Scripted, request_hash_is_the_approved_one);
}

/// A taken selling label is named with the app that holds it, as data only: the error's own text
/// leaves out what the app asked for. No other scope is refused this way.
#[test]
fn test_app_approval_names_a_taken_label_and_its_app() {
    let taken = |scope: &str| {
        map_signer_error(SignerError::Refused(Refusal::ScopeTaken {
            scope: scope.into(),
            app_id: [6; 16],
        }))
    };
    let error = taken("paykit_request:books");
    let WalletError::Permanent { failure } = &error else {
        panic!("{error:?}");
    };
    assert_eq!(failure.code(), "label_taken");
    let (label, app_id) = ("books".to_owned(), vec![6; 16]);
    assert!(failure.taken_label() == Some(TakenLabel { label, app_id }));
    let text = format!("{error} {error:?} {}", failure.context());
    assert!(!text.contains("books"), "{text}");
    for scope in ["paykit_request", "notes"] {
        assert!(matches!(taken(scope), WalletError::ApprovalRefused));
    }
}

/// A request read from its link alone, with no identity key and no signer.
#[test]
fn test_app_request_reads_the_app_from_its_link() -> TestResult {
    let keys = AppKeys::from_secrets([3; 32], [4; 32]);
    let scopes = ["paykit_request:books", "notes"];
    let asking = Asking::for_scopes_with_paths(keys, &scopes, &[], [21; 32])?;
    let signed = serde_json::to_vec(asking.request.signed())?;
    let identity = IdentityKey::from_secret([5; 32]);
    let request = read_app_request(link(&asking.auth, &signed, Some(&identity), None)?)?;
    assert_eq!(request.app_id, asking.keys.app_id_bytes());
    assert_eq!(request.request_hash, asking.request.hash());
    assert_eq!(request.client_id, asking.auth.client_id);
    let (label, name) = ("books".to_owned(), "notes".to_owned());
    assert_eq!(
        request.scopes,
        [AppScope::RequestLabel { label }, AppScope::Other { name }]
    );
    assert_eq!(request.expected_signer, Some(identity.public().to_vec()));
    let unnamed = read_app_request(asking_link(&asking)?)?;
    assert_eq!(unnamed.expected_signer, None);
    Ok(())
}

#[test]
fn test_app_request_refuses_another_sign_in_and_another_apps_key() -> TestResult {
    // The link names its app by the signing key alone, which the App ID derives from. With
    // another app's key, or another sign-in's secret, the signature no longer fits it.
    let keys = AppKeys::from_secrets([3; 32], [4; 32]);
    let asking = Asking::for_scopes_with_paths(keys, LABELLED, &[], [21; 32])?;
    let whole = asking_link(&asking)?;
    // The app's own key signs its request again, with the App ID given. The link carries the
    // signature, and its reader builds the signed body again.
    let signed_as = |app_id: [u8; 16]| -> TestResult<String> {
        let mut body = asking.request.body().clone();
        body.app_id = app_id;
        let signed = asking
            .keys
            .sign_doc(labels::sig::APP_REQUEST, &[], body.to_json()?);
        Ok(whole.replace(&asking.request.signed().sig, &signed.sig))
    };
    assert_eq!(signed_as(asking.keys.app_id_bytes())?, whole);
    read_app_request(whole.clone())?;

    let foreign = AppKeys::from_secrets([6; 32], [7; 32]);
    let foreign_app = signed_as(foreign.app_id_bytes())?;
    let other_key = whole.replace(
        &b64(&asking.keys.signing_public()),
        &b64(&foreign.signing_public()),
    );
    let other_sign_in = whole.replace(&b64(&asking.auth.secret), &b64(&[22; 32]));
    for link in [foreign_app, other_key, other_sign_in] {
        assert_ne!(link, whole);
        assert!(matches!(
            read_app_request(link),
            Err(WalletError::InvalidInput { field }) if field == "sign-in link"
        ));
    }
    Ok(())
}

#[test]
fn test_app_scope_names_every_scope() {
    let label = "books".to_owned();
    let prefix = "paykit-cap".to_owned();
    for (name, scope) in [
        ("paykit_pay", AppScope::Pay),
        ("paykit_request", AppScope::Request),
        ("paykit_request:books", AppScope::RequestLabel { label }),
        ("paykit_settlements", AppScope::Settlements),
        ("paykit_recovery", AppScope::Recovery),
        ("paykit_allowance", AppScope::Allowance),
        ("paykit_allowance_execute", AppScope::AllowanceExecute),
        ("paykit_contacts", AppScope::Contacts),
        ("paykit_manage_contacts", AppScope::ManageContacts),
        ("paykit_ext:paykit-cap", AppScope::Extension { prefix }),
        ("swap", AppScope::Swap),
        ("swap_provide", AppScope::SwapProvide),
    ] {
        assert_eq!(AppScope::from(&name.to_owned()), scope);
    }
    for name in ["notes", "paykit_future", "paykit_ext:cap", "swap:books"] {
        let name = name.to_owned();
        assert_eq!(AppScope::from(&name), AppScope::Other { name });
    }
}
