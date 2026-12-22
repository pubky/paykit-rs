//! A first enrollment that failed goes on at the next approval call, and only one another
//! installation overtook asks for a restore (Paykit spec 3.2; Dispatch account binding 3).

use super::{
    method::Account,
    wallet::{host, run},
};
use crate::{
    self_enroll::map_signer_error, SelfEnrollmentApproval, WalletEnrollment, WalletError,
    WalletFailure, WalletHost, WalletScopes,
};
use pubky_dispatch_client::{
    testing::{Fault, ScriptedDispatch},
    transport::MockTransport,
};
use pubky_dispatch_core::http::ErrorCode;
use pubky_dispatch_harness::{Backend, World};
use pubky_dispatch_signer::Refusal;
use serde_json::{json, Value};
use std::{collections::HashSet, error::Error, sync::Arc};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

const ORIGIN: &str = "https://first.example";
const REFERENCE: [u8; 16] = [1; 16];

/// A wallet that approves its own enrollment, and the Dispatch it enrolls at.
struct Wallet {
    dispatch: Arc<ScriptedDispatch>,
    transport: Arc<MockTransport>,
    enrollment: Arc<WalletEnrollment>,
    host: WalletHost,
    secret: [u8; 32],
    caps: String,
    request: Vec<u8>,
    _root: tempfile::TempDir,
}

impl Wallet {
    async fn new(world: &World) -> TestResult<Self> {
        let id = world.identity("wallet")?;
        let clock = world.clock().clone();
        let dispatch = ScriptedDispatch::unenrolled_at(id.key(), [4; 32], clock.clone(), ORIGIN);
        let transport = dispatch.transport();
        let root = tempfile::tempdir()?;
        let account = Arc::new(Account::open(root.path(), clock));
        let mut host =
            Arc::into_inner(host(world, root.path(), account)).ok_or("the host is shared")?;
        host.transport = transport.clone();
        let enrollment = WalletEnrollment::new(host.store.clone());
        let begun = enrollment.begin_enrollment(REFERENCE.into()).await?;
        let caps = format!("{}:rw", begun.app_record_path);
        let request = enrollment
            .prepare_enrollment(
                REFERENCE.into(),
                "wallet.example".into(),
                [8; 32].into(),
                caps.clone(),
                [9; 32].into(),
                WalletScopes {
                    pay: true,
                    ..Default::default()
                },
            )
            .await?
            .signed_request;
        Ok(Self {
            dispatch,
            transport,
            enrollment,
            host,
            secret: id.key().secret_bytes(),
            caps,
            request,
            _root: root,
        })
    }

    async fn approve(&self) -> Result<SelfEnrollmentApproval, WalletError> {
        self.host
            .approve_own_enrollment(
                self.secret.into(),
                ORIGIN.into(),
                self.request.clone(),
                "wallet.example".into(),
                [8; 32].into(),
                self.caps.clone(),
                [9; 32].into(),
            )
            .await
    }

    /// The approval joins the wallet: the first enrollment is whole.
    async fn joins(&self) -> TestResult {
        let approved = self.approve().await?;
        self.enrollment
            .accept_approval(REFERENCE.into(), approved.identity, approved.claim)
            .await?;
        self.host.complete_enrollment(REFERENCE.into()).await?;
        Ok(())
    }

    fn refuse(&self, path: &str, code: ErrorCode, current: Value) {
        self.dispatch.fail_next(Fault::Error {
            path: path.into(),
            code,
            current,
        });
    }

    /// The enrollment requests that reached the Dispatch, and how many differ.
    fn enrollments(&self) -> (usize, usize) {
        let sent: Vec<_> = self
            .transport
            .requests()
            .into_iter()
            .filter(|request| request.path_and_query == "/v1/enroll")
            .map(|request| request.body)
            .collect();
        (sent.len(), sent.iter().collect::<HashSet<_>>().len())
    }
}

/// The code of a call that failed at the service, which a host shows or tries again.
fn failure(result: Result<SelfEnrollmentApproval, WalletError>) -> TestResult<String> {
    let failure: Arc<WalletFailure> = match result {
        Err(
            WalletError::RetryLater { failure }
            | WalletError::NotSent { failure }
            | WalletError::NeedsUser { failure }
            | WalletError::OutcomeUnknown { failure }
            | WalletError::Permanent { failure },
        ) => failure,
        other => return Err(format!("not a failure of the service: {other:?}").into()),
    };
    Ok(failure.code.clone())
}

async fn unchecked_answer(world: &World) -> TestResult {
    // An intermediary answers in the service's place, once, for each request of the step.
    let mut wallet = Wallet::new(world).await?;
    world
        .add_dispatch(ORIGIN, &[&world.identity("wallet")?])
        .await?;
    wallet.host.transport = world.transport();
    for (method, path) in [("GET", "/account"), ("POST", "/v1/enroll")] {
        world.refuse(method, path, 502, "unavailable");
        assert_eq!(failure(wallet.approve().await)?, "bad_service_signature");
    }
    wallet.joins().await?;
    assert_eq!(world.enrollments_sent(), 1);
    Ok(())
}

#[test]
fn test_first_setup_goes_on_after_an_unchecked_answer() {
    run(Backend::Scripted, unchecked_answer);
}

async fn refused(world: &World) -> TestResult {
    let wallet = Wallet::new(world).await?;
    // A refusal that lasts is asked about once a call, with the same signed request.
    for calls in 1..=3 {
        wallet.refuse("/v1/enroll", ErrorCode::BadRequest, Value::Null);
        assert_eq!(failure(wallet.approve().await)?, "dispatch_bad_request");
        assert_eq!(wallet.enrollments(), (calls, 1));
    }
    wallet.joins().await?;
    assert_eq!(wallet.enrollments(), (4, 1));
    Ok(())
}

#[test]
fn test_first_setup_sends_a_refused_request_once_a_call() {
    run(Backend::Scripted, refused);
}

async fn expired(world: &World) -> TestResult {
    let wallet = Wallet::new(world).await?;
    wallet.dispatch.fail_next(Fault::Unreachable {
        path: "/v1/enroll".into(),
        after: 0,
    });
    assert_eq!(failure(wallet.approve().await)?, "transport");
    world.advance_ms(301_000);
    // The expired request, then the new one that takes its place, in one call.
    wallet.joins().await?;
    assert_eq!(wallet.enrollments(), (3, 2));
    Ok(())
}

#[test]
fn test_first_setup_replaces_an_expired_request() {
    run(Backend::Scripted, expired);
}

async fn overtaken(world: &World) -> TestResult {
    let wallet = Wallet::new(world).await?;
    wallet.refuse(
        "/v1/enroll",
        ErrorCode::Conflict,
        json!({ "binding": "changed" }),
    );
    for _ in 0..2 {
        assert!(matches!(
            wallet.approve().await,
            Err(WalletError::SignerRestoreRequired)
        ));
    }
    assert_eq!(wallet.enrollments(), (1, 1));
    Ok(())
}

#[test]
fn test_first_setup_overtaken_asks_for_a_restore() {
    run(Backend::Scripted, overtaken);
}

async fn overtaken_taken_over(world: &World) -> TestResult {
    let id = world.identity("wallet")?;
    world.add_dispatch(ORIGIN, &[&id]).await?;
    let mut wallets = Vec::new();
    for _ in 0..2 {
        let mut wallet = Wallet::new(world).await?;
        wallet.host.transport = world.transport();
        wallets.push(wallet);
    }
    let [late, first] = &wallets[..] else {
        return Err("two wallets".into());
    };
    world.refuse("POST", "/v1/enroll", 502, "unavailable");
    assert_eq!(failure(late.approve().await)?, "bad_service_signature");
    first.joins().await?;

    assert!(matches!(
        late.approve().await,
        Err(WalletError::SignerRestoreRequired)
    ));
    // Another installation signs, so nothing here acts for the identity by itself.
    assert!(matches!(
        late.host.apps(late.secret.into()).await,
        Err(WalletError::NotSigner)
    ));
    assert!(matches!(
        late.host
            .restore_own_signer(late.secret.into(), [7; 16].into())
            .await,
        Err(WalletError::NotSigner)
    ));
    // The user takes over signing, and the same request is approved.
    late.host.take_over_signing(late.secret.into()).await?;
    late.joins().await?;
    assert_eq!(late.host.apps(late.secret.into()).await?.len(), 2);
    Ok(())
}

#[test]
fn test_first_setup_overtaken_goes_on_after_a_take_over() {
    run(Backend::Scripted, overtaken_taken_over);
}

/// Neither refusal ends by calling again: a pending set-up the service's new store doesn't
/// allow is answered as another origin is, and a Homeserver copy that doesn't read as a stop.
#[test]
fn test_first_setup_names_a_refusal_that_lasts() {
    let answer = |refusal: Refusal| map_signer_error(refusal.into());
    assert!(matches!(
        answer(Refusal::FirstEnrollmentUnavailable),
        WalletError::EnrollmentConflict
    ));
    assert!(matches!(
        answer(Refusal::HomeserverCopyUnreadable),
        WalletError::Recovery { failure } if failure.code() == "stopped"
    ));
}

/// An approval signed with the device's clock too far off waits for the user to set it, not
/// for time.
#[test]
fn test_approval_names_a_device_clock_off() {
    let refused = map_signer_error(
        Refusal::ClockOff {
            device_ms: 0,
            dispatch_ms: 1,
        }
        .into(),
    );
    assert!(
        matches!(&refused, WalletError::NeedsUser { failure } if failure.code() == "device_clock_off"),
        "{refused:?}"
    );
}
