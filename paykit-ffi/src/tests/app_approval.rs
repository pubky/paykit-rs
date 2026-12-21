//! Another app's request to join the identity, the identity's apps and their revocation, by
//! the wallet that is its signer (Paykit spec 3.1, 3.2; Dispatch spec 12.1, 12.2).

use super::{
    method::Account,
    storage::DeviceStore,
    wallet::{host, run},
};
use crate::{
    read_app_request, AppPermission, AppReviewView, AppScope, AppStandingView, NativeWallet,
    StorageError, WalletEnrollment, WalletError, WalletHost, WalletScopes,
};
use pubky_dispatch_client::{approval::ApprovalLink, testing::TestIdentity};
use pubky_dispatch_core::{
    enc::{b64, pubky_id, zbase32_encode},
    keys::{AppKeys, IdentityKey},
    labels,
    records::{app_record_path, AuthRequest},
};
use pubky_dispatch_harness::{parties::Asking, Backend, World};
use std::{error::Error, path::Path, sync::Arc};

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
    let mut grant = format!(
        "pubkyauth://signin_grant?caps={}&relay=https://relay.example/inbox/&cid={}&cpk={}&secret={}",
        auth.caps,
        auth.client_id,
        pubky_id(&auth.client_key),
        b64(&auth.secret)
    );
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

/// The link of a request, naming no identity and proposing no origin.
pub(super) fn asking_link(asking: &Asking) -> TestResult<String> {
    let signed = serde_json::to_vec(asking.request.signed())?;
    link(&asking.auth, &signed, None, None)
}

/// Approve the request with the signer the wallet holds.
pub(super) async fn approve(
    world: &World,
    host: &WalletHost,
    id: &TestIdentity,
    asking: &Asking,
) -> TestResult {
    let (request, auth) = (asking.request.signed().clone(), asking.auth.clone());
    Ok(host
        .with_signer(world.keyring(id)?, async |signer, _| {
            let refused = |_| WalletError::ApprovalRefused;
            let review = signer.review(&request, &auth).map_err(refused)?;
            signer.approve(review).await.map_err(refused)?;
            Ok(())
        })
        .await?)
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
    const ORIGIN: &str = "https://own-signer.payments.test";

    async fn start(world: &World, root: &Path) -> TestResult<Self> {
        let id = world.identity("own-signer")?;
        world.add_dispatch(Self::ORIGIN, &[&id]).await?;
        let account = Arc::new(Account::open(root, world.clock().clone()));
        let host = host(world, root, account);
        let enrollment = WalletEnrollment::new(Arc::new(DeviceStore::open(root)));
        let reference = vec![42; 16];
        let info = enrollment.begin_enrollment(reference.clone()).await?;
        let auth = AuthRequest {
            client_id: "wallet.example".into(),
            client_key: [7; 32],
            caps: format!("{}:rw", info.app_record_path),
            secret: [13; 32],
        };
        let scopes = WalletScopes {
            pay: true,
            ..Default::default()
        };
        let request = enrollment
            .prepare_enrollment(
                reference.clone(),
                auth.client_id.clone(),
                auth.client_key.into(),
                auth.caps.clone(),
                auth.secret.into(),
                scopes,
            )
            .await?;
        let own_link = link(&auth, &request.signed_request, None, None)?;
        let approved = host
            .approve_own_enrollment(
                id.key().secret_bytes().into(),
                Self::ORIGIN.into(),
                request.signed_request,
                auth.client_id.clone(),
                auth.client_key.into(),
                auth.caps.clone(),
                auth.secret.into(),
            )
            .await?;
        enrollment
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
    // The identity's own Dispatch, not the one the link proposes.
    assert_eq!(review.dispatch_origin, OwnSigner::ORIGIN);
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

    // Nothing was sent, and neither app is listed.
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
    own.wallet.receive().await?;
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
    own.wallet.receive().await?;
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

    // It takes over: from then on it answers, and the first device doesn't.
    other.restore_own_signer(own.secret()).await?;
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
fn test_app_request_refuses_another_sign_in_and_a_foreign_app_id() -> TestResult {
    let keys = AppKeys::from_secrets([3; 32], [4; 32]);
    let asking = Asking::for_scopes_with_paths(keys, LABELLED, &[], [21; 32])?;
    let whole = asking_link(&asking)?;
    let request = b64(&serde_json::to_vec(asking.request.signed())?);
    // The app's own key signs its request again, with the App ID given.
    let signed_as = |app_id: [u8; 16]| -> TestResult<String> {
        let mut body: serde_json::Value =
            serde_json::from_slice(&asking.request.signed().body_bytes()?)?;
        body["app_id"] = zbase32_encode(&app_id).into();
        let body = serde_json::to_vec(&body)?;
        let signed = asking.keys.sign_doc(labels::sig::APP_REQUEST, &[], body);
        Ok(whole.replace(&request, &b64(&serde_json::to_vec(&signed)?)))
    };
    read_app_request(signed_as(asking.keys.app_id_bytes())?)?;

    let foreign = AppKeys::from_secrets([6; 32], [7; 32]).app_id_bytes();
    let other_sign_in = whole.replace(&b64(&asking.auth.secret), &b64(&[22; 32]));
    for link in [signed_as(foreign)?, other_sign_in] {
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
