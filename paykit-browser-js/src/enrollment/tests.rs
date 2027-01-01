//! An enrollment against a signer at the Dispatch client's scripted Dispatch. Native only, as
//! its test support is a dev-dependency there only.

use super::*;
use crate::error::StorageError;
use crate::test_world::paykit_spec;
use crate::testing::NoWait;
use paykit_sdk::rail::FakeRail;
use pubky_dispatch_client::clock::{Clock, TestClock};
use pubky_dispatch_client::store::{Fault, FaultStore, MemoryStore};
use pubky_dispatch_client::testing::{Seeds, TestHomeserver, TestIdentity, TestSigner, START_MS};
use pubky_dispatch_core::records::{AppCertBody, ListedApp, DEFAULT_CERT_LIFETIME_MS};
use pubky_dispatch_core::scopes::Permission;

const REFERENCE: [u8; 16] = [1; 16];

/// A page's device store and the user's signer.
struct World {
    store: Arc<FaultStore>,
    signer: TestSigner,
    rail: Arc<FakeRail>,
}

impl World {
    fn new() -> Self {
        let clock = Arc::new(TestClock::new(START_MS));
        Self {
            store: Arc::new(FaultStore::new(Arc::new(MemoryStore::new()), Fault::None)),
            signer: TestSigner::new(
                TestIdentity::new(&Seeds::default(), "alice"),
                Arc::clone(&clock),
                Arc::new(TestHomeserver::new()),
                paykit_spec(),
            ),
            rail: Arc::new(FakeRail::with_clock(clock as Arc<dyn Clock>)),
        }
    }

    fn identity(&self) -> [u8; 32] {
        self.signer.identity().public()
    }

    /// The enrollments of the store, as a page that just opened finds them.
    fn page(&self) -> Enrollment {
        Enrollment::new(Arc::clone(&self.store) as Arc<dyn StateStore>)
    }

    /// Begin and prepare a wallet's enrollment.
    async fn prepared(&self) -> (AuthRequest, EnrollmentRequest) {
        let info = self.page().begin(REFERENCE, wallet()).await.unwrap();
        let auth = sign_in(&info.capabilities);
        let request = self
            .page()
            .prepare(REFERENCE, auth.clone(), wallet())
            .await
            .unwrap();
        (auth, request)
    }

    /// The signer's claim for `request`, with a certificate for `scopes`.
    fn claim(
        &self,
        auth: &AuthRequest,
        request: &EnrollmentRequest,
        scopes: &RequestedScopes,
    ) -> Vec<u8> {
        let key = self.signer.identity().key();
        let request =
            AppRequest::verify(&serde_json::from_slice(&request.signed_request).unwrap()).unwrap();
        let body = request.body();
        let cert = AppCert::issue(
            key,
            AppCertBody::new(
                self.identity(),
                body.signing_key,
                body.bundle_key,
                scopes.scopes.clone(),
                &scopes.permissions,
                START_MS,
                START_MS + DEFAULT_CERT_LIFETIME_MS,
            ),
        )
        .unwrap();
        let listed = ListedApp {
            app_id: cert.app_id(),
            cert: cert.hash(),
        };
        let doc = self.signer.next_doc(|doc| {
            doc.apps.retain(|app| app.app_id != listed.app_id);
            doc.apps.push(listed);
        });
        let doc = doc.unwrap();
        let has_keys = |scope: &str| self.signer.spec().has_keys(scope);
        let approval = Approval::issue(key, &request, cert, doc, &has_keys).unwrap();
        ApprovalClaim::sign(key, auth, &approval)
            .unwrap()
            .plaintext()
    }

    /// An enrollment up to its accepted approval. Returns the claim.
    async fn approved(&self) -> Vec<u8> {
        let (auth, request) = self.prepared().await;
        let claim = self.claim(&auth, &request, &wallet().build().unwrap());
        self.accept(self.identity(), &claim).await.unwrap();
        claim
    }

    async fn accept(&self, identity: [u8; 32], claim: &[u8]) -> Result<(), WalletError> {
        self.page()
            .accept_approval(REFERENCE, identity, claim.to_vec())
            .await
    }

    async fn complete(&self) -> Result<Paykit, WalletError> {
        let env = self.signer.env(Arc::clone(&self.store) as Arc<_>);
        self.page()
            .complete(
                REFERENCE,
                env,
                PaykitConfig::default(),
                Arc::clone(&self.rail) as Arc<_>,
                Arc::new(NoWait),
            )
            .await
    }

    /// The stored record's bytes.
    async fn record(&self) -> Vec<u8> {
        let store = self.page().open(REFERENCE).await.unwrap();
        store.get(RECORD_KEY).await.unwrap().unwrap()
    }

    async fn put_record(&self, record: &[u8]) {
        let mut store = self.page().open(REFERENCE).await.unwrap();
        let mut batch = WriteBatch::new();
        batch.put(store.namespace(), RECORD_KEY, record).unwrap();
        store.commit(batch).await.unwrap();
    }

    /// The name of the stored state.
    async fn state(&self) -> &'static str {
        let store = self.page().open(REFERENCE).await.unwrap();
        match State::read(&store).await.unwrap() {
            None => "none",
            Some(State::Pending { request: None, .. }) => "begun",
            Some(State::Pending { .. }) => "prepared",
            Some(State::Approved { .. }) => "approved",
            Some(State::Joined { .. }) => "joined",
        }
    }
}

fn wallet() -> AppScopes {
    AppScopes::new().pay()
}

fn sign_in(capabilities: &str) -> AuthRequest {
    AuthRequest {
        client_id: "wallet.example".into(),
        client_key: [7; 32],
        caps: capabilities.into(),
        secret: [8; 32],
    }
}

/// The case of a refused call, with the field of an input error.
fn refused<T>(result: Result<T, WalletError>) -> (&'static str, &'static str) {
    match result {
        Ok(_) => panic!("accepted"),
        Err(WalletError::InvalidInput { field }) => ("InvalidInput", field),
        Err(other) => (other.case(), ""),
    }
}

#[tokio::test]
async fn test_enrollment_begin_again_gives_the_same_app() {
    let world = World::new();
    let first = world.page().begin(REFERENCE, wallet()).await.unwrap();
    assert_eq!(
        first.capabilities,
        wallet().build().unwrap().capabilities(&first.app_id)
    );
    let again = world.page().begin(REFERENCE, wallet()).await.unwrap();
    assert_eq!(again, first);
    // Another reference is another app.
    let other = world.page().begin([2; 16], wallet()).await.unwrap();
    assert_ne!(other.app_id, first.app_id);
}

#[tokio::test]
async fn test_enrollment_begin_refuses_scopes_that_make_no_request() {
    let world = World::new();
    let label = paykit_lib::Label::parse("shop1").unwrap();
    for scopes in [
        AppScopes::new(),
        // One that sells under every label, and under one label only.
        AppScopes::new().request().request_label(&label),
    ] {
        let begun = world.page().begin(REFERENCE, scopes).await;
        assert_eq!(refused(begun), ("InvalidInput", "scopes"));
    }
    assert_eq!(world.state().await, "none");
}

#[tokio::test]
async fn test_enrollment_begin_gives_no_app_id_it_did_not_store() {
    let world = World::new();
    world.store.fail_put_once(RECORD_KEY);
    let begun = world.page().begin(REFERENCE, wallet()).await;
    assert!(matches!(
        begun,
        Err(WalletError::Storage {
            failure: StorageError::Unavailable
        })
    ));
    assert_eq!(world.state().await, "none");
}

#[tokio::test]
async fn test_enrollment_prepare_again_gives_the_same_request() {
    let world = World::new();
    let (auth, request) = world.prepared().await;
    let signed: SignedDoc = serde_json::from_slice(&request.signed_request).unwrap();
    let verified = AppRequest::verify(&signed).unwrap();
    assert_eq!(verified.hash(), request.request_hash);
    assert!(verified.binds(&auth));
    let again = world.page().prepare(REFERENCE, auth, wallet()).await;
    assert_eq!(again.unwrap(), request);
}

#[tokio::test]
async fn test_enrollment_prepare_conflicts_with_another_sign_in_or_other_scopes() {
    let world = World::new();
    let (auth, _) = world.prepared().await;
    let mut secret = auth.clone();
    secret.secret = [9; 32];
    let mut client = auth.clone();
    client.client_id = "other.example".into();
    for (auth, scopes) in [
        (secret, wallet()),
        (client, wallet()),
        (auth.clone(), wallet().allowance()),
    ] {
        let prepared = world.page().prepare(REFERENCE, auth, scopes).await;
        assert_eq!(refused(prepared), ("EnrollmentConflict", ""));
    }
}

#[tokio::test]
async fn test_enrollment_prepare_checks_the_capabilities() {
    let world = World::new();
    let info = world.page().begin(REFERENCE, wallet()).await.unwrap();
    let first = info.capabilities.split(',').next().unwrap();
    for capabilities in [
        // Without the folder of the payer's role.
        first.to_owned(),
        // With all of the Dispatch's own folder.
        format!("{},/priv/pubky-dispatch/v1/:rw", info.capabilities),
        String::new(),
    ] {
        let auth = sign_in(&capabilities);
        let prepared = world.page().prepare(REFERENCE, auth, wallet()).await;
        assert_eq!(refused(prepared), ("InvalidInput", "capabilities"));
    }
    assert_eq!(world.state().await, "begun");
    // A further folder of the app's own is the user's to approve.
    let auth = sign_in(&format!("{},/pub/wallet.example/:rw", info.capabilities));
    let prepared = world.page().prepare(REFERENCE, auth, wallet()).await;
    assert_eq!(prepared.unwrap().app_id, info.app_id);
}

#[tokio::test]
async fn test_enrollment_steps_need_the_step_before() {
    let world = World::new();
    let unavailable = ("EnrollmentUnavailable", "");
    let prepared = world
        .page()
        .prepare(REFERENCE, sign_in("/pub/a/:rw"), wallet())
        .await;
    assert_eq!(refused(prepared), unavailable);
    assert_eq!(
        refused(world.accept(world.identity(), b"claim").await),
        unavailable
    );
    assert_eq!(refused(world.complete().await), unavailable);
    world.page().begin(REFERENCE, wallet()).await.unwrap();
    assert_eq!(
        refused(world.accept(world.identity(), b"claim").await),
        unavailable
    );
    assert_eq!(refused(world.complete().await), unavailable);
    world.prepared().await;
    assert_eq!(refused(world.complete().await), unavailable);
}

#[tokio::test]
async fn test_enrollment_accept_again_is_idempotent() {
    let world = World::new();
    let claim = world.approved().await;
    assert_eq!(world.state().await, "approved");
    world.accept(world.identity(), &claim).await.unwrap();
    world.complete().await.unwrap();
    world.accept(world.identity(), &claim).await.unwrap();
    assert_eq!(world.state().await, "joined");
}

#[tokio::test]
async fn test_enrollment_another_identity_or_claim_conflicts() {
    let world = World::new();
    let claim = world.approved().await;
    let mut other_claim = claim.clone();
    other_claim[0] ^= 1;
    for step in ["approved", "joined"] {
        assert_eq!(world.state().await, step);
        for (identity, claim) in [([3; 32], &claim), (world.identity(), &other_claim)] {
            assert_eq!(
                refused(world.accept(identity, claim).await),
                ("EnrollmentConflict", "")
            );
        }
        world.complete().await.unwrap();
    }
}

#[tokio::test]
async fn test_enrollment_refuses_a_claim_that_does_not_verify() {
    let world = World::new();
    let (auth, request) = world.prepared().await;
    let claim = world.claim(&auth, &request, &wallet().build().unwrap());
    let mut altered = claim.clone();
    altered[0] ^= 1;
    let stranger = TestIdentity::new(&Seeds::default(), "mallory").public();
    for (identity, claim) in [
        (world.identity(), &b"short"[..]),
        (world.identity(), &altered),
        (stranger, &claim),
    ] {
        assert_eq!(
            refused(world.accept(identity, claim).await),
            ("ApprovalRefused", "")
        );
    }
    // Nothing was kept of them: the genuine one is still taken.
    assert_eq!(world.state().await, "prepared");
    world.accept(world.identity(), &claim).await.unwrap();
}

#[tokio::test]
async fn test_enrollment_refuses_the_approval_of_another_request() {
    let world = World::new();
    world.prepared().await;
    let other = [2; 16];
    let info = world.page().begin(other, wallet()).await.unwrap();
    let auth = sign_in(&info.capabilities);
    let prepared = world.page().prepare(other, auth.clone(), wallet()).await;
    // Both sign-ins have the same secret, so the claim's signature verifies.
    let claim = world.claim(&auth, &prepared.unwrap(), &wallet().build().unwrap());
    assert_eq!(
        refused(world.accept(world.identity(), &claim).await),
        ("ApprovalRefused", "")
    );
}

#[tokio::test]
async fn test_enrollment_takes_more_or_fewer_of_paykits_scopes() {
    for granted in [AppScopes::new().contacts(), wallet().request()] {
        let world = World::new();
        let (auth, request) = world.prepared().await;
        let claim = world.claim(&auth, &request, &granted.build().unwrap());
        world.accept(world.identity(), &claim).await.unwrap();
        world.complete().await.unwrap();
    }
}

#[tokio::test]
async fn test_enrollment_refuses_a_certificate_it_cannot_run_with() {
    let asked = wallet().build().unwrap();
    let scopes = |scopes: &[&str]| scopes.iter().map(|&s| s.to_owned()).collect::<Vec<_>>();
    for (granted, permissions) in [
        // Another protocol's scope beside Paykit's, and alone.
        (
            [asked.scopes.clone(), scopes(&["chat"])].concat(),
            asked.permissions.clone(),
        ),
        (scopes(&["chat"]), asked.permissions.clone()),
        // A scope without one it requires (Paykit spec 3.1).
        (scopes(&["paykit_pay"]), Permission::ALL.to_vec()),
        // A permission missing.
        (asked.scopes.clone(), asked.permissions[1..].to_vec()),
    ] {
        let world = World::new();
        let (auth, request) = world.prepared().await;
        let granted = RequestedScopes::new(granted, permissions);
        let claim = world.claim(&auth, &request, &granted);
        assert_eq!(
            refused(world.accept(world.identity(), &claim).await),
            ("ApprovalRefused", ""),
            "{granted:?}"
        );
        assert_eq!(world.state().await, "prepared");
    }
}

#[tokio::test]
async fn test_enrollment_complete_joins_once_and_then_loads() {
    let world = World::new();
    world.approved().await;
    let app = world.complete().await.unwrap();
    assert_eq!(app.identity(), world.identity());
    let cert = app.app().cert().hash();
    drop(app);
    assert_eq!(world.state().await, "joined");
    // The client refuses a second join of an app, so this is a load.
    let again = world.complete().await.unwrap();
    assert_eq!(again.app().cert().hash(), cert);
}

#[tokio::test]
async fn test_enrollment_complete_after_a_stop_past_the_join_loads_the_app() {
    let world = World::new();
    world.approved().await;
    // The app joined, and the enrollment's own write after it fails.
    world.store.fail_put_once(RECORD_KEY);
    assert_eq!(refused(world.complete().await), ("Storage", ""));
    assert_eq!(world.state().await, "approved");
    let app = world.complete().await.unwrap();
    assert_eq!(app.identity(), world.identity());
    assert_eq!(world.state().await, "joined");
}

#[tokio::test]
async fn test_enrollment_complete_joins_only_when_no_app_is_there() {
    let world = World::new();
    world.approved().await;
    // The app's own record can't be read once. A join right after would go through.
    world.store.fail_get(b"meta", 0);
    assert_eq!(refused(world.complete().await), ("Storage", ""));
    assert_eq!(world.state().await, "approved");
    world.complete().await.unwrap();
}

#[tokio::test]
async fn test_enrollment_complete_conflicts_with_an_app_of_another_approval() {
    let world = World::new();
    let (auth, request) = world.prepared().await;
    let prepared = world.record().await;
    let asked = wallet().build().unwrap();
    let claim = world.claim(&auth, &request, &asked);
    world.accept(world.identity(), &claim).await.unwrap();
    world.complete().await.unwrap();
    // The same app, approved again with another certificate, is in the store already.
    world.put_record(&prepared).await;
    let granted = wallet().allowance().build().unwrap();
    let claim = world.claim(&auth, &request, &granted);
    world.accept(world.identity(), &claim).await.unwrap();
    assert_eq!(refused(world.complete().await), ("EnrollmentConflict", ""));
    assert_eq!(world.state().await, "approved");
}

#[tokio::test]
async fn test_enrollment_complete_conflicts_with_an_app_of_another_identity() {
    let world = World::new();
    world.approved().await;
    let app_id = world.complete().await.unwrap().app().cert().app_id();
    let other = State::Joined {
        app_id,
        identity: [3; 32],
        claim_hash: [4; 32],
    };
    world.put_record(&serde_json::to_vec(&other).unwrap()).await;
    assert_eq!(refused(world.complete().await), ("EnrollmentConflict", ""));
}

#[tokio::test]
async fn test_enrollment_is_over_once_joined() {
    let world = World::new();
    let (auth, request) = world.prepared().await;
    let claim = world.claim(&auth, &request, &wallet().build().unwrap());
    world.accept(world.identity(), &claim).await.unwrap();
    // Approved, the request can still be shown again.
    let again = world
        .page()
        .prepare(REFERENCE, auth.clone(), wallet())
        .await;
    assert_eq!(again.unwrap(), request);
    world.complete().await.unwrap();
    let prepared = world.page().prepare(REFERENCE, auth, wallet()).await;
    assert_eq!(refused(prepared), ("EnrollmentUnavailable", ""));
    // The record keeps no key of the app.
    let record: serde_json::Value = serde_json::from_slice(&world.record().await).unwrap();
    let members: Vec<_> = record["Joined"].as_object().unwrap().keys().collect();
    assert_eq!(members, ["app_id", "claim_hash", "identity"]);
}

#[tokio::test]
async fn test_enrollment_record_fits_the_buffer_it_is_written_to() {
    async fn assert_fits(world: &World, state: &str) {
        assert_eq!(world.state().await, state);
        let len = world.record().await.len();
        let store = world.page().open(REFERENCE).await.unwrap();
        let max = State::read(&store).await.unwrap().unwrap().max_record_len();
        assert!(len <= max, "{state}: {len} bytes, {max} at most");
    }
    let world = World::new();
    world.page().begin(REFERENCE, wallet()).await.unwrap();
    assert_fits(&world, "begun").await;
    world.prepared().await;
    assert_fits(&world, "prepared").await;
    world.approved().await;
    assert_fits(&world, "approved").await;
    world.complete().await.unwrap();
    assert_fits(&world, "joined").await;
}

#[tokio::test]
async fn test_enrollment_unreadable_record_is_corrupt_and_kept() {
    let world = World::new();
    world.put_record(b"{}").await;
    let begun = world.page().begin(REFERENCE, wallet()).await;
    assert!(matches!(
        begun,
        Err(WalletError::Storage {
            failure: StorageError::Corrupt
        })
    ));
    assert_eq!(world.record().await, b"{}");
}

#[tokio::test]
async fn test_enrollment_held_by_another_page_is_in_use() {
    let world = World::new();
    let held = world.page().open(REFERENCE).await.unwrap();
    let begun = world.page().begin(REFERENCE, wallet()).await;
    assert!(matches!(
        begun,
        Err(WalletError::Storage {
            failure: StorageError::InUse
        })
    ));
    drop(held);
    world.page().begin(REFERENCE, wallet()).await.unwrap();
}
