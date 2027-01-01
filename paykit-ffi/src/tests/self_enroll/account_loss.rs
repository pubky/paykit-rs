//! Starting the account again after its Dispatch lost the account's data (Dispatch spec 12.6,
//! 12.8; Paykit spec 7.3).

use super::*;
use crate::{
    fixed,
    tests::{
        app_approval::{asking_link, shop},
        reconcile,
    },
    AccountLoss, AccountLossReason, AccountStart, PaymentDecision, PaymentOptions, PaymentOutcome,
    PaymentRefusal, ReconciliationFinish, RefusalKind, RequestId,
};
use paykit_lib::{
    Asset, Decimal, PaymentAmount, PaymentEndpointIdentifier, PaymentEndpointPayload,
    PaymentReference,
};
use paykit_sdk::{Paykit, RequestDestination, RequestDraft};
use pubky_dispatch_client::{
    client::SentRequest,
    testing::{Fault, ScriptedDispatch, Seeds},
    transport::{BoxFuture, Header, Request, Response, Transport},
};
use pubky_dispatch_core::{
    enc::b64,
    http::{header, sign_response, NoticeReason, RecoveryNotice, ResponseParts},
    keys::IdentityKey,
    records::{AccountObservationBody, EnrollmentAnswer},
};
use pubky_dispatch_signer::{Alert, AppStanding, Source};
use serde_json::json;
use std::{
    collections::BTreeMap,
    sync::{atomic::AtomicU32, Mutex},
};
use tokio::sync::Notify;

/// The generation a first enrollment gives.
const FIRST: u64 = 1;

/// A Dispatch beside the one the identities are set up at.
const ANOTHER: &str = "https://another.payments.test";

fn loss(generation: u64) -> AccountLoss {
    AccountLoss {
        dispatch_origin: ORIGIN.into(),
        generation,
        reason: AccountLossReason::DataLost,
    }
}

/// The Dispatch as it answers with `key`: what `says` gives for a request, which isn't sent
/// then, is signed with it, and discovery and an enrollment's answer name it (Dispatch wire
/// 7.4.1). Any other answer stays as it is.
struct Answers<F> {
    inner: Arc<dyn Transport>,
    key: IdentityKey,
    says: F,
}

/// The key the Dispatch at `ORIGIN` signs with.
fn its_key() -> IdentityKey {
    IdentityKey::from_secret(Seeds::default().seed(&format!("service/{ORIGIN}")))
}

/// Another key than that one. An account that hasn't followed the change to it is still
/// answered under the earlier one (Dispatch spec 12.5).
fn new_key() -> IdentityKey {
    IdentityKey::from_secret([9; 32])
}

/// The body of a refusal (Dispatch wire 7.6).
fn refusal(code: &str, current: serde_json::Value) -> serde_json::Value {
    json!({ "code": code, "message": "a test", "current": current })
}

impl<F> Transport for Answers<F>
where
    F: Fn(&Request) -> Option<(u16, serde_json::Value)> + Send + Sync,
{
    fn sleep(&self, ms: u64) -> BoxFuture<'static, ()> {
        self.inner.sleep(ms)
    }

    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        Box::pin(async move {
            let said = (self.says)(&request);
            // One that isn't sent takes only the time of the answer to a public read.
            let mut sent = request.clone();
            if said.is_some() {
                let account = request.path_and_query.split('/').nth(2).unwrap();
                sent.method = "GET".into();
                sent.path_and_query = format!("/v1/{account}/identity");
                (sent.headers, sent.body) = (Vec::new(), Vec::new());
            }
            let mut answer = self.inner.send(sent).await?;
            let asks = |path| request.path_and_query.ends_with(path);
            if let Some((status, body)) = said {
                (answer.status, answer.body) = (status, serde_json::to_vec(&body).unwrap());
            } else if asks("/account") && answer.status == 200 {
                let mut told = AccountObservationBody::from_json(&answer.body).unwrap();
                told.service_key = self.key.public();
                answer.body = told.to_json().unwrap();
            } else if asks("/enroll") && answer.status == 200 {
                let mut told = EnrollmentAnswer::from_json(&answer.body).unwrap();
                told.service_key = self.key.public();
                answer.body = told.to_json().unwrap();
            } else {
                return Ok(answer);
            }
            sign(&self.key, &request, true, &mut answer);
            Ok(answer)
        })
    }
}

/// Sign `answer` to `request` with `key` and no head, as given once the Dispatch had `read` the
/// request's body, or before that (Dispatch wire 7.1).
fn sign(key: &IdentityKey, request: &Request, read: bool, answer: &mut Response) {
    let asked = SentRequest::of(request);
    let parts = ResponseParts {
        status: answer.status,
        request: asked.received(read),
        server_time: answer.header(header::SERVER_TIME).unwrap(),
        head: None,
        body: &answer.body,
    };
    let signed = b64(&sign_response(key, &parts));
    let replaced = [header::SERVICE_SIGNATURE, header::HEAD];
    answer.headers.retain(|h| {
        !replaced
            .iter()
            .any(|name| h.name.eq_ignore_ascii_case(name))
    });
    let signed = Header::new(header::SERVICE_SIGNATURE, &signed);
    answer.headers.push(signed);
}

/// What a Dispatch that went back to `before`, an earlier version of the account, says until an
/// enrollment starts the account again.
fn went_back(
    before: SignedDoc,
) -> impl Fn(&Request) -> Option<(u16, serde_json::Value)> + Send + Sync {
    let again = AtomicBool::new(false);
    move |request| {
        let path = request.path_and_query.as_str();
        if path.ends_with("/enroll") {
            again.store(true, Ordering::SeqCst);
        }
        if again.load(Ordering::SeqCst) {
            return None;
        }
        match request.method.as_str() {
            "GET" if path.ends_with("/apps") => {
                Some((200, json!({ "apps": [], "identity": before })))
            }
            "PUT" => {
                let current = json!({ "identity": before });
                Some((409, refusal("stale_identity", current)))
            }
            _ => None,
        }
    }
}

/// An intermediary that shows readers an earlier answer of the Dispatch to the public read.
struct Replays {
    inner: Arc<dyn Transport>,
    earlier: Response,
}

impl Transport for Replays {
    fn sleep(&self, ms: u64) -> BoxFuture<'static, ()> {
        self.inner.sleep(ms)
    }

    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        if request.method == "GET" && request.path_and_query.ends_with("/identity") {
            return Box::pin(async { Ok(self.earlier.clone()) });
        }
        self.inner.send(request)
    }
}

/// The way to the Dispatch, on which each request that is `held` waits until `go`, and tells
/// `reached` that it does.
struct Waits<F> {
    inner: Arc<dyn Transport>,
    held: F,
    reached: Arc<Notify>,
    go: Arc<Notify>,
}

impl<F: Fn(&Request) -> bool + Send + Sync> Transport for Waits<F> {
    fn sleep(&self, ms: u64) -> BoxFuture<'static, ()> {
        self.inner.sleep(ms)
    }

    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        Box::pin(async move {
            if (self.held)(&request) {
                self.reached.notify_one();
                self.go.notified().await;
            }
            self.inner.send(request).await
        })
    }
}

impl Installation<'_> {
    /// Make the calls of this installation through what `between` makes of its transport.
    fn through<T: Transport + 'static>(&mut self, between: impl FnOnce(Arc<dyn Transport>) -> T) {
        let mut host = WalletHost::clone(&self.host);
        host.transport = Arc::new(between(host.transport));
        self.host = Arc::new(host);
    }

    /// Leave a step of this device's signer that doesn't read, beside records that do.
    fn damage_flow(&self) -> TestResult {
        let changed = connect(&self.root.path().join("wallet.sqlite")).execute(
            "INSERT INTO wallet (ns, k, v) SELECT ns, CAST('flow' AS BLOB), x'00' FROM wallet
             WHERE ns LIKE 'signer/%' AND k = CAST('state' AS BLOB)",
            [],
        )?;
        assert_eq!(changed, 1);
        Ok(())
    }

    async fn start_again(&self, saved: &[u8], lost: u64) -> Result<LocalSigner, WalletError> {
        self.start(Some(saved), ORIGIN, Some(loss(lost))).await
    }

    /// The user's tap to manage the pubky here, whichever installation signed before, on a
    /// device where nothing tells the loss.
    async fn sign_again(&self) -> Result<LocalSigner, WalletError> {
        self.start(None, ORIGIN, None).await
    }

    /// What the user confirms before setting the account up again.
    async fn survey(&self, saved: Option<&[u8]>) -> Result<AccountStart, WalletError> {
        let secret = self.id.key().secret_bytes().into();
        let saved = saved.map(<[u8]>::to_vec);
        self.host
            .survey_account_start(secret, saved, ORIGIN.into())
            .await
    }

    /// The signer stops here and the call without a loss changes nothing. The user is shown what
    /// a new start does, no app of which has to connect again, and confirms it.
    async fn set_up_again(&self, saved: Option<&[u8]>) -> TestResult<LocalSigner> {
        let (world, id) = (self.world, self.id);
        let held = at_dispatch(world, id).await?;
        let files = published(world, id).await?;
        let stopped = self.start(saved, ORIGIN, None).await;
        assert_eq!(code(&stopped).as_deref(), Some("stopped"), "{stopped:?}");
        let shown = self.survey(saved).await?;
        assert_eq!(shown.cut_off, Vec::<Vec<u8>>::new());
        assert_eq!(shown.loss.generation, held.generation());
        assert_eq!(at_dispatch(world, id).await?.hash(), held.hash());
        assert!(published(world, id).await? == files);
        Ok(self.start(saved, ORIGIN, Some(shown.loss)).await?)
    }

    async fn start(
        &self,
        saved: Option<&[u8]>,
        origin: &str,
        loss: Option<AccountLoss>,
    ) -> Result<LocalSigner, WalletError> {
        let secret = self.id.key().secret_bytes().into();
        let saved = saved.map(<[u8]>::to_vec);
        self.host
            .start_account_again(secret, saved, origin.into(), loss)
            .await
    }
}

/// The identities `names`, whose accounts one Dispatch holds.
async fn identities<const N: usize>(
    world: &World,
    names: [&str; N],
) -> TestResult<[TestIdentity; N]> {
    let ids: Vec<_> = names
        .into_iter()
        .map(|name| world.identity(name))
        .collect::<Result<_, _>>()?;
    world
        .add_dispatch(ORIGIN, &ids.iter().collect::<Vec<_>>())
        .await?;
    ids.try_into().map_err(|_| "identities".into())
}

/// An installation that signs for `id` and its wallet, which read everything there is, and the
/// signer ID the app saved.
async fn joined<'a>(
    world: &'a World,
    id: &'a TestIdentity,
) -> TestResult<(Installation<'a>, Arc<NativeWallet>, Vec<u8>)> {
    let own = Installation::new(world, id)?;
    let wallet = own.join(own.ask(1).await?).await?;
    while wallet.receive().await?.more {}
    let saved = at_dispatch(world, id).await?;
    assert_eq!(saved.generation(), FIRST);
    Ok((own, wallet, saved.body().signer.into()))
}

/// The Dispatch loses the account, and with `permanent` its operator says it stays lost.
/// The account the user starts again is a later one than the one lost (Dispatch account
/// binding 1).
async fn lose(world: &World, id: &TestIdentity, permanent: bool) -> TestResult {
    world.advance_ms(1_000);
    Box::pin(world.lose_account(ORIGIN, id)).await?;
    if permanent {
        Box::pin(world.retire(ORIGIN, id, FIRST)).await?;
    }
    Ok(())
}

/// The Dispatch and the Homeserver hold `generation`, named by `signer`.
async fn started(world: &World, id: &TestIdentity, generation: u64, signer: &[u8]) -> TestResult {
    let held = at_dispatch(world, id).await?;
    assert_eq!(held.generation(), generation);
    assert_eq!(held.body().signer, signer);
    let shown = world.files().identity_doc(&id.public());
    assert_eq!(shown.map(|doc| doc.hash()), Some(held.hash()));
    Ok(())
}

/// The wallet reads and finishes its reconciliation, and then works at `generation`.
async fn goes_on(world: &World, wallet: &NativeWallet, generation: u64) -> TestResult {
    for _ in 0..12 {
        let read = wallet.receive().await?;
        if read.stopped {
            return Err(format!("stopped at {}", read.generation).into());
        }
        if matches!(
            wallet.finish_reconciliation().await?,
            ReconciliationFinish::Done { .. }
        ) {
            assert_eq!(read.generation, generation);
            assert!(wallet.recovery_required().await?.is_none());
            assert!(wallet.restore_state().await?.alarm.is_none());
            let peer = world.identity("friend")?.public();
            wallet.keep_peer(peer.into()).await?;
            assert!(wallet.admits(peer.into()).await?);
            return Ok(());
        }
    }
    Err("the wallet did not finish its reconciliation".into())
}

/// On the device that signs, whether or not the operator said that the account stays lost.
/// The signer keeps its ID, and the call made again changes nothing.
async fn on_the_usual_records(world: &World, permanent: bool) -> TestResult {
    let [id] = identities(world, ["usual"]).await?;
    let (own, wallet, saved) = joined(world, &id).await?;
    lose(world, &id, permanent).await?;
    assert!(wallet.receive().await?.stopped);

    let first = own.start_again(&saved, FIRST).await?;
    assert_eq!(first.signer_id, saved);
    assert!(first.cut_off.is_empty() && !first.records_replaced);
    started(world, &id, 2, &saved).await?;
    let files = published(world, &id).await?;
    assert_eq!(own.start_again(&saved, FIRST).await?, first);
    started(world, &id, 2, &saved).await?;
    assert!(published(world, &id).await? == files);

    goes_on(world, &wallet, 2).await?;
    wallet.shutdown().await?;
    // A second loss of the same account.
    lose(world, &id, false).await?;
    own.start_again(&saved, 2).await?;
    started(world, &id, 3, &saved).await
}

#[test]
fn test_start_account_again_on_the_usual_records() {
    for backend in [Backend::Scripted, Backend::Service] {
        run(backend, async |world| {
            on_the_usual_records(world, false).await
        });
        run(backend, async |world| {
            on_the_usual_records(world, true).await
        });
    }
}

/// A new phone holds the wallet's backup and the signer ID it saved, and no signer's records.
async fn on_a_new_phone(world: &World) -> TestResult {
    let [id] = identities(world, ["phone"]).await?;
    let (own, wallet, saved) = joined(world, &id).await?;
    let app = wallet.app_id().await?;
    let backup = wallet.backup().await?;
    wallet.shutdown().await?;
    drop(own);
    lose(world, &id, true).await?;

    let phone = Installation::new(world, &id)?;
    // The other calls that make a device the signer need the account at its Dispatch.
    for lasting in [phone.restore(&saved).await, phone.take_over().await] {
        assert!(
            matches!(&lasting, Err(WalletError::Recovery { failure })
                if failure.code == "dispatch_recovery_required"),
            "{lasting:?}"
        );
    }
    let wallet = phone.host.restore(app, backup).await?;
    let first = phone.start_again(&saved, FIRST).await?;
    assert_ne!(first.signer_id, saved);
    assert!(first.cut_off.is_empty() && !first.records_replaced);
    started(world, &id, 2, &first.signer_id).await?;
    // The answer was lost, so the app still has the old ID.
    assert_eq!(phone.start_again(&saved, FIRST).await?, first);
    started(world, &id, 2, &first.signer_id).await?;
    goes_on(world, &wallet, 2).await?;
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_start_account_again_on_a_new_phone() {
    run(Backend::Scripted, on_a_new_phone);
    run(Backend::Service, on_a_new_phone);
}

/// The device's records are behind a version it signed itself, don't read, or hold a restore
/// that stopped at its delivery.
async fn on_other_records(world: &World) -> TestResult {
    let cases = ["behind", "damaged", "unfinished"];
    for (case, id) in cases.into_iter().zip(identities(world, cases).await?) {
        let (own, wallet, saved) = joined(world, &id).await?;
        let older = own.device_backup()?;
        own.with_signer(async |signer| {
            signer.set_record_max_age(Some(86_400)).await?;
            Ok(())
        })
        .await?;
        let here = match case {
            "behind" => &older,
            "damaged" => {
                own.damage()?;
                &own
            }
            _ => {
                own.stop_a_restore(&saved).await?;
                &own
            }
        };
        lose(world, &id, false).await?;
        let first = here.start_again(&saved, FIRST).await?;
        assert!(first.cut_off.is_empty(), "{case}");
        assert_eq!(first.records_replaced, case != "behind", "{case}");
        started(world, &id, 2, &first.signer_id).await?;
        assert_eq!(
            here.start_again(&saved, FIRST).await?.signer_id,
            first.signer_id
        );
        started(world, &id, 2, &first.signer_id).await?;
        goes_on(world, &wallet, 2).await?;
        wallet.shutdown().await?;
    }
    Ok(())
}

#[test]
fn test_start_account_again_on_records_behind_damaged_or_unfinished() {
    run(Backend::Scripted, on_other_records);
    run(Backend::Service, on_other_records);
}

/// What the Homeserver shows of an identity's own files after the loss.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Files {
    Missing,
    Unreadable,
    /// `identity.json` as another holder of the identity key signed it, at the same version.
    Another,
}

/// The Homeserver shows another body than the Dispatch, signed at the same version.
async fn publish_another(world: &World, id: &TestIdentity) -> TestResult {
    let another = serde_json::to_vec(&another_body(world, id).await?)?;
    publish(world, id, IDENTITY_PATH, &another).await
}

/// Another body at the version the Dispatch holds, signed with the identity key.
async fn another_body(world: &World, id: &TestIdentity) -> TestResult<SignedDoc> {
    let mut body = at_dispatch(world, id).await?.body().clone();
    body.record_max_age = Some(43_201);
    Ok(IdentityDoc::sign(id.key(), body)?.signed().clone())
}

/// `identity.json` is missing, doesn't read, or shows another body, which holds publication
/// back until the user has seen it: on the device that signs, and on a new phone, from the
/// signer's backup.
async fn without_the_public_copy(world: &World) -> TestResult {
    let names = ["one", "two", "three", "four", "five"];
    let cases = [
        (Files::Missing, false),
        (Files::Missing, true),
        (Files::Unreadable, false),
        (Files::Unreadable, true),
        (Files::Another, false),
    ];
    for ((file, new_phone), id) in cases.into_iter().zip(identities(world, names).await?) {
        let case = format!("{file:?}, new phone {new_phone}");
        let (own, wallet, saved) = joined(world, &id).await?;
        match file {
            Files::Missing => world.files().remove(id.public(), IDENTITY_PATH),
            Files::Unreadable => publish(world, &id, IDENTITY_PATH, b"{").await?,
            Files::Another => publish_another(world, &id).await?,
        }
        lose(world, &id, false).await?;
        let here = if new_phone {
            Installation::new(world, &id)?
        } else {
            own
        };
        let first = here.start_again(&saved, FIRST).await?;
        // A copy this device didn't sign is no reason to keep the ID it signed with.
        let keeps = !new_phone && file != Files::Another;
        assert_eq!(first.signer_id == saved, keeps, "{case}");
        assert!(
            first.cut_off.is_empty() && !first.records_replaced,
            "{case}"
        );
        started(world, &id, 2, &first.signer_id).await?;
        assert_eq!(here.start_again(&saved, FIRST).await?, first, "{case}");
        started(world, &id, 2, &first.signer_id).await?;
        goes_on(world, &wallet, 2).await?;
        wallet.shutdown().await?;
    }
    Ok(())
}

#[test]
fn test_start_account_again_without_the_public_identity_copy() {
    run(Backend::Scripted, without_the_public_copy);
    run(Backend::Service, without_the_public_copy);
}

/// With no copy left anywhere nothing names a signer, and the identity key alone goes on: the
/// account starts at a later generation than any before, and each app connects again. So it
/// does with the button for a phone that is gone, which gives neither an ID nor a loss. The
/// Dispatch the loss names is the account's, whichever one the host sets identities up at.
async fn with_the_key_alone(world: &World) -> TestResult {
    let names = ["told", "asked"];
    for (case, id) in names.into_iter().zip(identities(world, names).await?) {
        let (own, wallet, saved) = joined(world, &id).await?;
        wallet.shutdown().await?;
        drop(own);
        world.files().remove(id.public(), IDENTITY_PATH);
        if case == "told" {
            publish(world, &id, SIGNER_BACKUP_PATH, b"{").await?;
        } else {
            world.files().remove(id.public(), SIGNER_BACKUP_PATH);
        }
        lose(world, &id, case == "asked").await?;

        let phone = Installation::new(world, &id)?;
        let start = async || {
            if case == "told" {
                let told = Some(loss(FIRST));
                phone.start(Some(&saved), ANOTHER, told).await
            } else {
                phone.sign_again().await
            }
        };
        let first = start().await?;
        assert_ne!(first.signer_id, saved, "{case}");
        assert!(first.cut_off.is_empty(), "{case}");
        let held = at_dispatch(world, &id).await?;
        assert!(held.generation() > 2 && held.body().apps.is_empty());
        started(world, &id, held.generation(), &first.signer_id).await?;
        assert_eq!(start().await?, first, "{case}");
        assert_eq!(at_dispatch(world, &id).await?.hash(), held.hash(), "{case}");
        let wallet = phone.join(phone.ask(2).await?).await?;
        wallet.receive().await?;
        wallet.shutdown().await?;
    }
    Ok(())
}

#[test]
fn test_start_account_again_with_the_identity_key_alone() {
    run(Backend::Scripted, with_the_key_alone);
    run(Backend::Service, with_the_key_alone);
}

/// Another installation, such as Pubky Ring, signs: nothing changes here, whether or not this
/// device knows it yet, and there the account starts again.
async fn while_another_signs(world: &World) -> TestResult {
    let [id] = identities(world, ["another"]).await?;
    let (own, wallet, saved) = joined(world, &id).await?;
    let ring = Installation::new(world, &id)?;
    let named = ring.take_over().await?;
    lose(world, &id, false).await?;
    let files = published(world, &id).await?;
    let phone = Installation::new(world, &id)?;
    for here in [&own, &own, &phone] {
        let records = here.signer_records()?;
        let refused = here.start_again(&saved, FIRST).await;
        assert!(
            matches!(refused, Err(WalletError::NotSigner)),
            "{refused:?}"
        );
        assert_eq!(here.signer_records()?, records);
        assert!(published(world, &id).await? == files);
    }
    assert_eq!(ring.start_again(&named, FIRST).await?.signer_id, named);
    started(world, &id, 2, &named).await?;
    goes_on(world, &wallet, 2).await?;
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_start_account_again_changes_nothing_while_another_installation_signs() {
    run(Backend::Scripted, while_another_signs);
    run(Backend::Service, while_another_signs);
}

/// Another installation takes over while the call is under way: it finished a start that isn't
/// past the loss, and is about to make the next one. That one isn't made over the version the
/// other installation signed.
async fn while_another_takes_over(world: &World) -> TestResult {
    let [id] = identities(world, ["meanwhile"]).await?;
    let (mut own, wallet, saved) = joined(world, &id).await?;
    wallet.shutdown().await?;
    lose(world, &id, false).await?;
    world.unreachable("PUT", "/identity");
    assert!(own.start_again(&saved, FIRST).await.is_err());
    assert_eq!(world.faults_left(), 0);

    let (reached, go) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let delivered = AtomicBool::new(false);
    own.through(|inner| Waits {
        inner,
        // The first question about the account after the delivery.
        held: move |request: &Request| {
            if request.method == "PUT" && request.path_and_query.ends_with("/identity") {
                delivered.store(true, Ordering::SeqCst);
            }
            request.path_and_query.ends_with("/account") && delivered.swap(false, Ordering::SeqCst)
        },
        reached: reached.clone(),
        go: go.clone(),
    });
    let ring = Installation::new(world, &id)?;
    let take_over = async {
        reached.notified().await;
        let named = ring.take_over().await;
        go.notify_one();
        named
    };
    let (refused, named) = tokio::join!(own.start_again(&saved, 2), take_over);
    let named = named?;
    assert!(
        matches!(refused, Err(WalletError::NotSigner)),
        "{refused:?}"
    );
    started(world, &id, 2, &named).await
}

#[test]
fn test_start_account_again_never_over_an_installation_that_took_over_meanwhile() {
    run(Backend::Scripted, while_another_takes_over);
    run(Backend::Service, while_another_takes_over);
}

/// Each step the call can stop at. Called again it finishes the same start, at the generation
/// after the lost one.
async fn stopped_part_way(world: &World) -> TestResult {
    let cases = ["enroll", "enrolled", "deliver", "delivered", "files"];
    for (case, id) in cases.into_iter().zip(identities(world, cases).await?) {
        for new_phone in [false, true] {
            let lost = FIRST + u64::from(new_phone);
            let name = format!("{case}, new phone {new_phone}");
            let (here, saved) = if new_phone {
                (
                    Installation::new(world, &id)?,
                    at_dispatch(world, &id).await?.body().signer.into(),
                )
            } else {
                let (own, wallet, saved) = joined(world, &id).await?;
                wallet.shutdown().await?;
                (own, saved)
            };
            lose(world, &id, false).await?;
            match case {
                "enroll" => world.unreachable("POST", "/enroll"),
                "enrolled" => world.lose_answer("POST", "/enroll"),
                "deliver" => world.unreachable("PUT", "/identity"),
                "delivered" => world.lose_answer("PUT", "/identity"),
                // The signer's backup and `identity.json`, both written after the delivery.
                _ => world.files().fail_writes(2, false),
            }
            let stopped = here.start_again(&saved, lost).await;
            assert!(
                stopped.is_err() && world.faults_left() == 0,
                "{name}: {stopped:?}"
            );
            let first = here.start_again(&saved, lost).await?;
            assert_eq!(first.signer_id == saved, !new_phone, "{name}");
            started(world, &id, lost + 1, &first.signer_id).await?;
        }
    }
    Ok(())
}

#[test]
fn test_start_account_again_finishes_a_start_that_stopped() {
    run(Backend::Scripted, stopped_part_way);
    run(Backend::Service, stopped_part_way);
}

/// While a start stands unfinished, the calls for the identity's other apps name it, and the
/// same start with no loss given finishes it: after that they go on. An approval that met it
/// needs a new review: the user's yes counts for an hour (Dispatch wire 3.10.1), and the start
/// can take longer.
async fn named_while_unfinished(world: &World) -> TestResult {
    let [id] = identities(world, ["unfinished"]).await?;
    let (own, wallet, saved) = joined(world, &id).await?;
    wallet.shutdown().await?;
    let secret = || Vec::from(id.key().secret_bytes());
    let link = asking_link(&shop(world, &id, "books", 21)?)?;
    let reviewed = own.host.review_app(secret(), link.clone()).await?;
    let approve = || reviewed.approve(secret(), Grants::new());
    lose(world, &id, false).await?;
    world.unreachable("PUT", "/identity");
    let stopped = own.start_again(&saved, FIRST).await;
    assert!(
        matches!(stopped, Err(WalletError::RetryLater { .. })),
        "{stopped:?}"
    );
    let apps = || own.host.apps(id.key().secret_bytes().into());
    for _ in 0..2 {
        let refused = apps().await.map(drop);
        assert!(
            matches!(&refused, Err(WalletError::Recovery { failure })
                if failure.code() == "account_start_unfinished"),
            "{refused:?}"
        );
    }
    let refused = approve().await;
    assert_eq!(code(&refused).as_deref(), Some("account_start_unfinished"));
    let first = own.start(Some(&saved), ORIGIN, None).await?;
    assert_eq!(first.signer_id, saved);
    started(world, &id, 2, &saved).await?;
    apps().await?;
    let refused = approve().await;
    assert!(
        matches!(&refused, Err(WalletError::InvalidInput { field }) if field == "review"),
        "{refused:?}"
    );
    own.host.review_app(secret(), link).await?;
    Ok(())
}

#[test]
fn test_start_account_again_is_named_by_the_calls_it_holds_up() {
    run(Backend::Scripted, named_while_unfinished);
    run(Backend::Service, named_while_unfinished);
}

/// A start that can't be finished never locks the user out: the call makes another one. An
/// answer of the Dispatch that no longer verifies can mean that it changed its key, once a
/// second one comes and the Dispatch says that it doesn't serve the start. A server error with
/// no signature is an outage, however often it comes, and the first start is finished after it.
/// So another one is made where a start an older copy of the device holds gave a generation
/// that is lost too.
async fn past_a_start_that_cannot_end(world: &World) -> TestResult {
    let names = ["blip", "changed", "outage", "older", "new phone"];
    for (case, id) in names.into_iter().zip(identities(world, names).await?) {
        let (own, wallet, saved) = joined(world, &id).await?;
        wallet.shutdown().await?;
        lose(world, &id, false).await?;
        let status = if case == "outage" { 503 } else { 404 };
        let refuse = || world.refuse("PUT", "/identity", status, "refused");
        refuse();
        let stopped = own.start_again(&saved, FIRST).await;
        let again = matches!(stopped, Err(WalletError::RetryLater { .. }));
        assert!(again, "{case}: {stopped:?}");
        if case == "outage" {
            for _ in 0..2 {
                refuse();
                refuse();
                let stopped = own.start_again(&saved, FIRST).await;
                let again = matches!(stopped, Err(WalletError::RetryLater { .. }));
                assert!(again, "{case}: {stopped:?}");
                assert_eq!(world.faults_left(), 0, "{case}");
            }
        }
        let (refusals, lost, given) = match case {
            "blip" => (1, FIRST, 2),
            "changed" => (2, FIRST, 3),
            // Nothing shows a start that wasn't delivered to a new phone, which makes its own.
            "outage" | "new phone" => (0, FIRST, 2),
            _ => (0, 2, 3),
        };
        for _ in 0..refusals {
            refuse();
        }
        let here = if case == "new phone" {
            Installation::new(world, &id)?
        } else {
            own
        };
        let first = here.start_again(&saved, lost).await;
        let first = first.map_err(|error| format!("{case}: {error:?}"))?;
        assert_eq!(world.faults_left(), 0, "{case}");
        started(world, &id, given, &first.signer_id).await?;
    }
    Ok(())
}

#[test]
fn test_start_account_again_past_a_start_that_cannot_end() {
    run(Backend::Scripted, past_a_start_that_cannot_end);
    run(Backend::Service, past_a_start_that_cannot_end);
}

/// The Dispatch changed its key, and answers for the account under the earlier one still. A
/// start made for that one can't be finished, so another is made under the new key, unless the
/// Dispatch says that it serves the first.
async fn past_a_changed_service_key(world: &World) -> TestResult {
    let names = ["not taken", "served"];
    for (case, id) in names.into_iter().zip(identities(world, names).await?) {
        let (mut own, wallet, saved) = joined(world, &id).await?;
        wallet.shutdown().await?;
        lose(world, &id, false).await?;
        if case == "not taken" {
            world.unreachable("PUT", "/identity");
            assert!(own.start_again(&saved, FIRST).await.is_err());
            assert_eq!(world.faults_left(), 0);
        } else {
            own.start_again(&saved, FIRST).await?;
        }
        own.through(|inner| Answers {
            inner,
            key: new_key(),
            says: |request: &Request| {
                let refused = (400, refusal("bad_request", json!(null)));
                (request.method == "PUT").then_some(refused)
            },
        });
        let enrollments = world.enrollments_sent();
        let answer = own.start_again(&saved, FIRST).await;
        let another = world.enrollments_sent() > enrollments;
        assert_eq!(another, case == "not taken", "{case}: {answer:?}");
        // The Dispatch behind has the earlier key only, so the new start waits there.
        assert_eq!(answer.is_err(), another, "{case}: {answer:?}");
    }
    Ok(())
}

#[test]
fn test_start_account_again_past_a_changed_service_key() {
    run(Backend::Scripted, past_a_changed_service_key);
    run(Backend::Service, past_a_changed_service_key);
}

/// The Dispatch changed its key, and the account it can't serve still answers under the earlier
/// one. A start stopped at its delivery, so the Homeserver's files name the earlier key still.
/// Called again with no loss, it finds the notice under that key, and goes on with the delivery.
async fn finds_a_notice_under_the_earlier_key(world: &World) -> TestResult {
    let [id] = identities(world, ["stopped"]).await?;
    let (mut own, wallet, saved) = joined(world, &id).await?;
    wallet.shutdown().await?;
    let files = published(world, &id).await?;
    Box::pin(world.restore_behind_mark(ORIGIN, &id)).await?;
    Box::pin(world.retire(ORIGIN, &id, FIRST)).await?;
    let deliveries = Arc::new(AtomicU32::new(0));
    let sent = deliveries.clone();
    own.through(|inner| Answers {
        inner,
        key: new_key(),
        says: move |request: &Request| {
            sent.fetch_add(u32::from(request.method == "PUT"), Ordering::SeqCst);
            None
        },
    });
    world.unreachable("PUT", "/identity");
    let stopped = own.start(Some(&saved), ORIGIN, None).await;
    assert!(stopped.is_err() && world.faults_left() == 0, "{stopped:?}");
    assert_eq!(deliveries.load(Ordering::SeqCst), 1);
    assert!(published(world, &id).await? == files);

    // The Dispatch behind has the earlier key only, so it takes no version naming another.
    let again = own.start(Some(&saved), ORIGIN, None).await;
    assert!(again.is_err());
    assert!(deliveries.load(Ordering::SeqCst) > 1, "{again:?}");
    Ok(())
}

#[test]
fn test_start_account_again_finds_a_notice_under_the_earlier_key() {
    run(Backend::Scripted, finds_a_notice_under_the_earlier_key);
    run(Backend::Service, finds_a_notice_under_the_earlier_key);
}

/// A notice for the generation before the one the Dispatch took last comes from before that
/// one, and starts nothing. Only one that says the mark is lost counts for the newest, since
/// the Dispatch can't tell the generation any more (Dispatch wire 7.6). A loss of that newest one
/// starts another whatever such a notice says. An answer it signs in an outage says nothing.
async fn on_what_a_notice_is_about(world: &World) -> TestResult {
    let names = [
        "earlier",
        "earlier, told",
        "earlier than the loss",
        "mark lost",
        "mark lost, told",
        "busy",
    ];
    for (case, id) in names.into_iter().zip(identities(world, names).await?) {
        let (mut own, wallet, saved) = joined(world, &id).await?;
        wallet.shutdown().await?;
        lose(world, &id, false).await?;
        own.start_again(&saved, FIRST).await?;
        let held = at_dispatch(world, &id).await?;
        let notice = RecoveryNotice {
            generation: FIRST,
            reason: if case.starts_with("mark") {
                NoticeReason::MarkLost
            } else {
                NoticeReason::Behind
            },
            permanent: true,
        };
        // The survey and the question find out the key first. The signer has its own, so what
        // it reads doesn't verify there.
        let asks = AtomicBool::new(false);
        own.through(|inner| Answers {
            inner,
            key: new_key(),
            says: move |request: &Request| {
                let asked = asks.swap(
                    request.path_and_query.ends_with("/account"),
                    Ordering::SeqCst,
                );
                if !request.path_and_query.ends_with("/apps") {
                    return None;
                }
                Some(match (case, asked) {
                    ("busy", _) => (429, refusal("rate_limited", json!(null))),
                    (_, true) => (503, refusal("recovery_required", notice.to_current())),
                    (_, false) => (404, refusal("not_found", json!(null))),
                })
            },
        });
        let enrollments = world.enrollments_sent();
        let told = match case {
            "earlier than the loss" => Some(loss(2)),
            _ => case.ends_with("told").then(|| loss(FIRST)),
        };
        let answer = own.start(Some(&saved), ORIGIN, told).await;
        let another = world.enrollments_sent() > enrollments;
        let lost = case.starts_with("mark") || case.ends_with("the loss");
        assert_eq!(another, lost, "{case}: {answer:?}");
        assert_eq!(at_dispatch(world, &id).await?.hash(), held.hash(), "{case}");
        if case == "busy" {
            let failure = answer.as_ref().err().and_then(WalletError::failure);
            let failure = failure.ok_or("the call went on")?;
            assert_eq!(failure.code(), "dispatch_rate_limited");
        } else if !another {
            let again = matches!(answer, Err(WalletError::RetryLater { .. }));
            assert!(again, "{case}: {answer:?}");
        }
    }
    Ok(())
}

#[test]
fn test_start_account_again_on_what_a_notice_is_about() {
    run(Backend::Scripted, on_what_a_notice_is_about);
    run(Backend::Service, on_what_a_notice_is_about);
}

/// The Dispatch's answer to a public read binds no reader and no time, so an intermediary can
/// show the one from the loss again once the account started again. It starts nothing.
async fn on_an_earlier_answer(world: &World) -> TestResult {
    let [id] = identities(world, ["earlier"]).await?;
    let (mut own, wallet, saved) = joined(world, &id).await?;
    wallet.shutdown().await?;
    lose_all_but(world, &id, Left::Nothing).await?;
    let path = format!("/v1/{}/identity", zbase32_encode(&id.public()));
    let earlier = world.request("GET", ORIGIN, &path).await?;
    assert_eq!(earlier.status, 404);
    own.start(Some(&saved), ORIGIN, None).await?;
    let held = at_dispatch(world, &id).await?;
    let mut phone = Installation::new(world, &id)?;
    for here in [&mut own, &mut phone] {
        let earlier = earlier.clone();
        here.through(|inner| Replays { inner, earlier });
    }
    own.start(Some(&saved), ORIGIN, None).await?;
    assert_eq!(at_dispatch(world, &id).await?.hash(), held.hash());
    let here = phone.sign_again().await?;
    started(world, &id, 2, &here.signer_id).await
}

#[test]
fn test_start_account_again_never_on_an_earlier_answer() {
    run(Backend::Scripted, on_an_earlier_answer);
    run(Backend::Service, on_an_earlier_answer);
}

/// The identity's set-up stopped between its enrollment and its first `identity.json`, for which
/// the Dispatch waits. Nothing is lost: the same call finishes that set-up, on this device and
/// on a new phone.
async fn leaves_a_first_set_up_to_finish(world: &World) -> TestResult {
    let names = ["here", "new phone"];
    for (case, id) in names.into_iter().zip(identities(world, names).await?) {
        let own = Installation::new(world, &id)?;
        world.unreachable("PUT", "/identity");
        let stopped = own.approve(&own.ask(1).await?).await;
        assert!(stopped.is_err() && world.faults_left() == 0, "{case}");
        let here = if case == "here" {
            own
        } else {
            Installation::new(world, &id)?
        };
        let first = here.sign_again().await;
        let first = first.map_err(|error| format!("{case}: {error:?}"))?;
        started(world, &id, FIRST, &first.signer_id).await?;
    }
    Ok(())
}

#[test]
fn test_start_account_again_leaves_a_first_set_up_to_finish() {
    run(Backend::Scripted, leaves_a_first_set_up_to_finish);
    run(Backend::Service, leaves_a_first_set_up_to_finish);
}

/// The Dispatch lost an account that its operator may still bring back. With no loss given, a new
/// phone starts nothing and names no loss either, though another phone began a start: nothing on
/// the Homeserver shows one that wasn't delivered. The phone that began it goes on, and makes
/// another one where an answer to it doesn't count, or where the Dispatch refuses it for good or
/// lost the account again.
async fn no_other_start_without_a_loss(world: &World) -> TestResult {
    let names = ["unsigned", "refused", "lost again"];
    for (case, id) in names.into_iter().zip(identities(world, names).await?) {
        let (mut own, wallet, saved) = joined(world, &id).await?;
        wallet.shutdown().await?;
        lose(world, &id, false).await?;
        world.unreachable("PUT", "/identity");
        assert!(own.start_again(&saved, FIRST).await.is_err(), "{case}");
        assert_eq!(world.faults_left(), 0, "{case}");
        let enrollments = world.enrollments_sent();
        let phone = Installation::new(world, &id)?;
        let waits = [
            phone.sign_again().await.err(),
            phone.survey(None).await.err(),
        ];
        for waits in waits {
            let again = matches!(waits, Some(WalletError::RetryLater { .. }));
            assert!(again, "{case}: {waits:?}");
        }
        assert_eq!(world.enrollments_sent(), enrollments, "{case}");
        match case {
            "unsigned" => {
                world.refuse("PUT", "/identity", 404, "refused");
                world.refuse("PUT", "/identity", 404, "refused");
            }
            "refused" => {
                let refused = AtomicBool::new(false);
                own.through(|inner| Answers {
                    inner,
                    key: its_key(),
                    says: move |request: &Request| {
                        let first =
                            request.method == "PUT" && !refused.swap(true, Ordering::SeqCst);
                        first.then(|| (400, refusal("bad_request", json!(null))))
                    },
                });
            }
            _ => lose(world, &id, false).await?,
        }
        let first = own.start(Some(&saved), ORIGIN, None).await;
        let first = first.map_err(|error| format!("{case}: {error:?}"))?;
        assert_eq!(world.faults_left(), 0, "{case}");
        started(world, &id, 3, &first.signer_id).await?;
    }
    Ok(())
}

#[test]
fn test_start_account_again_makes_no_other_start_without_a_loss() {
    run(Backend::Scripted, no_other_start_without_a_loss);
    run(Backend::Service, no_other_start_without_a_loss);
}

/// The Dispatch took a start, which this device's records don't know, and then can't serve the
/// account for a while. Its operator may still bring that back, so with no loss given nothing
/// starts, though these records hold a start. The account goes on once it is back.
async fn keeps_a_start_that_may_come_back(world: &World) -> TestResult {
    let names = ["answer lost", "records put back", "another phone", "unread"];
    for (case, id) in names.into_iter().zip(identities(world, names).await?) {
        let (own, wallet, saved) = joined(world, &id).await?;
        wallet.shutdown().await?;
        lose(world, &id, true).await?;
        if case == "answer lost" {
            world.lose_answer("PUT", "/identity");
        } else {
            world.unreachable("PUT", "/identity");
        }
        assert!(own.start_again(&saved, FIRST).await.is_err(), "{case}");
        assert_eq!(world.faults_left(), 0, "{case}");
        let mut older = own.device_backup()?;
        let mut saved = Some(saved);
        match case {
            "answer lost" => {}
            "another phone" => {
                let phone = Installation::new(world, &id)?;
                phone.start_again(&saved.take().unwrap(), FIRST).await?;
            }
            _ => {
                own.start_again(saved.as_deref().unwrap(), FIRST).await?;
            }
        }
        let held = at_dispatch(world, &id).await?;
        assert_eq!(held.generation(), 2, "{case}");

        Box::pin(world.set_account_missing(ORIGIN, &id, true)).await?;
        let direct = older.host.clone();
        if case == "unread" {
            older.through(|inner| Answers {
                inner,
                key: its_key(),
                says: |request: &Request| {
                    let asks = !request.path_and_query.ends_with("/account");
                    asks.then(|| (503, refusal("recovery_required", json!({}))))
                },
            });
        }
        let enrollments = world.enrollments_sent();
        for _ in 0..2 {
            let refused = older.start(saved.as_deref(), ORIGIN, None).await;
            assert_eq!(world.enrollments_sent(), enrollments, "{case}: {refused:?}");
            let told = code(&refused);
            assert_eq!(
                told.as_deref(),
                Some("dispatch_recovery_required"),
                "{case}"
            );
        }
        Box::pin(world.set_account_missing(ORIGIN, &id, false)).await?;
        older.host = direct;
        let here = older.start(saved.as_deref(), ORIGIN, None).await;
        let here = here.map_err(|error| format!("{case}: {error:?}"))?;
        started(world, &id, 2, &here.signer_id).await?;
    }
    Ok(())
}

#[test]
fn test_start_account_again_keeps_a_start_that_may_come_back() {
    run(Backend::Scripted, keeps_a_start_that_may_come_back);
    run(Backend::Service, keeps_a_start_that_may_come_back);
}

/// The Dispatch refused the start this device's records hold, for good, and took a later one,
/// from another phone or from this device before older records were put back. No other start is
/// made over that one, with a loss from before it or with none: the call says that it stopped,
/// and while the Dispatch is out that it is to be made again. The account set up again signs here.
async fn never_over_a_later_start(world: &World) -> TestResult {
    let names = ["asked", "told", "records put back", "out", "out, told"];
    for (case, id) in names.into_iter().zip(identities(world, names).await?) {
        let (mut own, wallet, saved) = joined(world, &id).await?;
        wallet.shutdown().await?;
        lose(world, &id, true).await?;
        let direct = own.host.clone();
        own.through(|inner| Answers {
            inner,
            key: its_key(),
            says: |request: &Request| {
                let refused = (400, refusal("bad_request", json!(null)));
                (request.method == "PUT").then_some(refused)
            },
        });
        let refused = own.start_again(&saved, FIRST).await;
        assert_eq!(code(&refused).as_deref(), Some("dispatch_bad_request"));
        own.host = direct;
        let older = own.device_backup()?;
        let mut kept = None;
        if case == "records put back" {
            own.start_again(&saved, FIRST).await?;
            kept = Some(saved);
        } else {
            let phone = Installation::new(world, &id)?;
            phone.start_again(&saved, FIRST).await?;
        }
        let held = at_dispatch(world, &id).await?;
        let files = published(world, &id).await?;
        let out = case.starts_with("out");
        if out {
            Box::pin(world.set_account_missing(ORIGIN, &id, true)).await?;
        }
        let told = || case.ends_with("told").then(|| loss(FIRST));
        if out {
            let enrollments = world.enrollments_sent();
            for _ in 0..2 {
                let waits = older.start(kept.as_deref(), ORIGIN, told()).await;
                assert_eq!(world.enrollments_sent(), enrollments, "{case}: {waits:?}");
                let again = matches!(waits, Err(WalletError::RetryLater { .. }));
                assert!(again, "{case}: {waits:?}");
            }
            Box::pin(world.set_account_missing(ORIGIN, &id, false)).await?;
        }
        assert_eq!(at_dispatch(world, &id).await?.hash(), held.hash(), "{case}");
        assert!(published(world, &id).await? == files, "{case}");
        let stopped = older.start(kept.as_deref(), ORIGIN, told()).await;
        assert_eq!(
            code(&stopped).as_deref(),
            Some("stopped"),
            "{case}: {stopped:?}"
        );
        let first = older.set_up_again(kept.as_deref()).await;
        let first = first.map_err(|error| format!("{case}: {error:?}"))?;
        started(world, &id, held.generation() + 1, &first.signer_id).await?;
    }
    Ok(())
}

#[test]
fn test_start_account_again_never_over_a_later_start() {
    run(Backend::Scripted, never_over_a_later_start);
    run(Backend::Service, never_over_a_later_start);
}

/// The start was enrolled for the mark the Dispatch kept, which is lost before the enrollment
/// arrives. The Dispatch refuses it from then on, so another one is made.
async fn past_an_enrollment_for_a_mark_that_is_gone(world: &World) -> TestResult {
    let [id] = identities(world, ["mark"]).await?;
    let (own, wallet, saved) = joined(world, &id).await?;
    lose(world, &id, false).await?;
    world.unreachable("POST", "/enroll");
    assert!(own.start_again(&saved, FIRST).await.is_err());
    assert_eq!(world.faults_left(), 0);
    Box::pin(world.lose_mark(ORIGIN, &id)).await?;
    let first = own.start_again(&saved, FIRST).await?;
    let given = at_dispatch(world, &id).await?.generation();
    started(world, &id, given, &first.signer_id).await?;
    goes_on(world, &wallet, given).await?;
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_start_account_again_past_an_enrollment_for_a_mark_that_is_gone() {
    run(
        Backend::Scripted,
        past_an_enrollment_for_a_mark_that_is_gone,
    );
    run(Backend::Service, past_an_enrollment_for_a_mark_that_is_gone);
}

/// Every copy is older than the loss the wallet tells, as after the Homeserver went back to
/// older files. The call doesn't answer that it is done at a generation the wallet is past
/// already, and gets past the loss when it is made again. So it does where the Dispatch kept
/// its mark of that generation, and takes no start before it. Both say to try again, since the
/// same call goes on.
async fn past_a_loss_no_copy_shows(world: &World) -> TestResult {
    let [id, marked] = identities(world, ["nothing left", "mark kept"]).await?;
    let (own, wallet, saved) = joined(world, &id).await?;
    wallet.shutdown().await?;
    lose_all_but(world, &id, Left::Nothing).await?;
    for given in 2..4 {
        let stopped = own.start_again(&saved, 3).await;
        let again = matches!(stopped, Err(WalletError::RetryLater { .. }));
        assert!(again, "{given}: {stopped:?}");
        assert_eq!(at_dispatch(world, &id).await?.generation(), given);
    }
    let first = own.start_again(&saved, 3).await?;
    started(world, &id, 4, &first.signer_id).await?;

    let (own, wallet, saved) = joined(world, &marked).await?;
    wallet.shutdown().await?;
    let older = own.device_backup()?;
    let files = published(world, &marked).await?;
    for lost in [FIRST, 2] {
        lose(world, &marked, false).await?;
        own.start_again(&saved, lost).await?;
    }
    lose(world, &marked, false).await?;
    for (path, file) in [IDENTITY_PATH, SIGNER_BACKUP_PATH].into_iter().zip(files) {
        publish(world, &marked, path, &file.ok_or("no file")?).await?;
    }
    for _ in 0..2 {
        let stopped = older.start_again(&saved, 3).await;
        let again = matches!(stopped, Err(WalletError::RetryLater { .. }));
        assert!(again, "{stopped:?}");
    }
    let first = older.start_again(&saved, 3).await?;
    started(world, &marked, 4, &first.signer_id).await
}

#[test]
fn test_start_account_again_past_a_loss_no_copy_shows() {
    run(Backend::Scripted, past_a_loss_no_copy_shows);
    run(Backend::Service, past_a_loss_no_copy_shows);
}

/// The Dispatch's operator started it empty, where the user's start stopped at its delivery, and
/// then had the old data back. The account goes on where it was, with its messages and records:
/// the next tap makes no other start, on the device that began that one or on a new phone, nor
/// where an intermediary answers in the Dispatch's place.
async fn an_account_that_came_back(world: &World) -> TestResult {
    let names = ["the device that began it", "new phone"];
    for (case, id) in names.into_iter().zip(identities(world, names).await?) {
        let (mut own, wallet, saved) = joined(world, &id).await?;
        wallet.shutdown().await?;
        let held = at_dispatch(world, &id).await?;
        world.advance_ms(1_000);
        let emptied = ScriptedDispatch::unenrolled_at_in_store(
            id.key(),
            its_key().secret_bytes(),
            world.clock().clone(),
            ORIGIN,
            [7; 16],
        );
        emptied.fail_next(Fault::Unanswered {
            path: "/identity".into(),
            after: 0,
        });
        let mut there = WalletHost::clone(&own.host);
        there.transport = emptied.transport();
        let host = std::mem::replace(&mut own.host, Arc::new(there));
        let stopped = own.start_again(&saved, FIRST).await;
        assert!(stopped.is_err(), "{case}: {stopped:?}");
        own.host = host;
        if case != "new phone" {
            world.refuse("PUT", "/identity", 404, "refused");
            world.refuse("PUT", "/identity", 404, "refused");
            let stopped = own.start(Some(&saved), ORIGIN, None).await;
            let again = matches!(stopped, Err(WalletError::RetryLater { .. }));
            assert!(again, "{case}: {stopped:?}");
            assert_eq!(world.faults_left(), 0, "{case}");
            assert_eq!(at_dispatch(world, &id).await?.hash(), held.hash(), "{case}");
        }

        let phone = Installation::new(world, &id)?;
        let (here, saved) = match case {
            "new phone" => (&phone, None),
            _ => (&own, Some(saved)),
        };
        let first = here.start(saved.as_deref(), ORIGIN, None).await;
        let first = first.map_err(|error| format!("{case}: {error:?}"))?;
        assert_eq!(first.cut_off, Vec::<Vec<u8>>::new(), "{case}");
        started(world, &id, FIRST, &first.signer_id).await?;
        assert_eq!(at_dispatch(world, &id).await?.body().apps, held.body().apps);
        here.approve(&here.ask(2).await?).await?;
    }
    Ok(())
}

#[test]
fn test_start_account_again_signs_for_an_account_that_came_back() {
    run(Backend::Scripted, an_account_that_came_back);
    run(Backend::Service, an_account_that_came_back);
}

/// The Dispatch took the start and serves it, and only its answers get lost on the way back:
/// whatever an intermediary answers instead, and to whichever request, no other start is made.
async fn never_over_a_start_that_is_served(world: &World) -> TestResult {
    let names = ["delivery 502", "delivery 404", "account"];
    for (case, id) in names.into_iter().zip(identities(world, names).await?) {
        let (own, wallet, saved) = joined(world, &id).await?;
        wallet.shutdown().await?;
        lose(world, &id, false).await?;
        let (here, path) = if case == "account" {
            own.start_again(&saved, FIRST).await?;
            world.files().remove(id.public(), SIGNER_BACKUP_PATH);
            (Installation::new(world, &id)?, ("GET", "/apps"))
        } else {
            world.lose_answer("PUT", "/identity");
            assert!(own.start_again(&saved, FIRST).await.is_err(), "{case}");
            (own, ("PUT", "/identity"))
        };
        let held = at_dispatch(world, &id).await?;
        assert_eq!(held.generation(), 2, "{case}");
        let status = if case == "delivery 404" { 404 } else { 502 };
        for _ in 0..2 {
            world.refuse(path.0, path.1, status, "refused");
            world.refuse(path.0, path.1, status, "refused");
            let stopped = here.start_again(&saved, FIRST).await;
            let again = matches!(stopped, Err(WalletError::RetryLater { .. }));
            assert!(again, "{case}: {stopped:?}");
            assert_eq!(world.faults_left(), 0, "{case}");
            assert_eq!(at_dispatch(world, &id).await?.hash(), held.hash(), "{case}");
        }
        let first = here.start_again(&saved, FIRST).await?;
        started(world, &id, 2, &first.signer_id).await?;
    }
    Ok(())
}

#[test]
fn test_start_account_again_never_starts_over_a_start_that_is_served() {
    run(Backend::Scripted, never_over_a_start_that_is_served);
    run(Backend::Service, never_over_a_start_that_is_served);
}

/// The signer stopped on another `identity.json` before the loss, and still holds that alarm:
/// the tap goes past it, so the new generation is published at once.
async fn past_an_alarm_the_signer_holds(world: &World) -> TestResult {
    let [id] = identities(world, ["alarmed"]).await?;
    let (own, wallet, saved) = joined(world, &id).await?;
    publish_another(world, &id).await?;
    let stopped = own.restore(&saved).await;
    let code = stopped.as_ref().err().and_then(WalletError::failure);
    assert_eq!(code.ok_or("the signer did not stop")?.code(), "stopped");
    lose(world, &id, false).await?;
    let first = own.start_again(&saved, FIRST).await?;
    started(world, &id, 2, &first.signer_id).await?;
    goes_on(world, &wallet, 2).await?;
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_start_account_again_past_an_alarm_the_signer_holds() {
    run(Backend::Scripted, past_an_alarm_the_signer_holds);
    run(Backend::Service, past_an_alarm_the_signer_holds);
}

/// The Dispatch serves the account, no loss is given, and the signer holds an alarm about what
/// the Homeserver shows. No call the wallet makes by itself ends it. The account set up again
/// does, with the ID the wallet saved or with none, and the calls it held back go on.
async fn ends_an_alarm_where_nothing_is_lost(world: &World) -> TestResult {
    let names = ["saved", "none saved"];
    for (case, id) in names.into_iter().zip(identities(world, names).await?) {
        let (own, wallet, saved) = joined(world, &id).await?;
        wallet.shutdown().await?;
        let held = at_dispatch(world, &id).await?;
        publish_another(world, &id).await?;
        let shown = world.files().identity_doc(&id.public());
        let app = own.ask(2).await?;
        for _ in 0..2 {
            let stopped = own.restore(&saved).await;
            assert_eq!(code(&stopped).as_deref(), Some("stopped"), "{case}");
            let stopped = own.approve(&app).await;
            assert_eq!(code(&stopped).as_deref(), Some("stopped"), "{case}");
            assert_eq!(world.files().identity_doc(&id.public()), shown);
            assert_eq!(at_dispatch(world, &id).await?.hash(), held.hash());
        }
        let saved = (case == "saved").then_some(saved);
        let first = own.set_up_again(saved.as_deref()).await;
        let first = first.map_err(|error| format!("{case}: {error:?}"))?;
        assert_eq!(first.cut_off, Vec::<Vec<u8>>::new(), "{case}");
        started(world, &id, 2, &first.signer_id).await?;
        own.approve(&app).await?;
    }
    Ok(())
}

#[test]
fn test_start_account_again_ends_an_alarm_where_nothing_is_lost() {
    run(Backend::Scripted, ends_an_alarm_where_nothing_is_lost);
    run(Backend::Service, ends_an_alarm_where_nothing_is_lost);
}

/// The Dispatch serves the account, the signer stopped at an alarm, and the app closed while the
/// user set the account up again. The next tap knows no loss. It finishes that start, wherever it
/// was cut off, makes no other and names the app that one cut off, and a call after it changes
/// nothing. Where the Dispatch refused the start for good, it answers that it stopped, and the
/// survey leads to the next one.
async fn begun_again_without_its_loss(world: &World) -> TestResult {
    let names = [
        "enroll",
        "enrolled",
        "deliver",
        "delivered",
        "files",
        "refused",
        "deliver, none saved",
        "delivered, none saved",
        "refused, none saved",
    ];
    for (case, id) in names.into_iter().zip(identities(world, names).await?) {
        let (mut own, wallet, signer) = joined(world, &id).await?;
        let app = wallet.app_id().await?;
        wallet.shutdown().await?;
        let stays = own.approve_unjoined(2).await?;
        // The Homeserver lists another certificate for the wallet, so no copy settles which one
        // is the newest, and a new start disconnects it.
        let mut body = at_dispatch(world, &id).await?.body().clone();
        let listed = body.apps.iter_mut().find(|listed| app == listed.app_id);
        listed.ok_or("the wallet isn't listed")?.cert = [7; 32];
        let another = serde_json::to_vec(IdentityDoc::sign(id.key(), body)?.signed())?;
        publish(world, &id, IDENTITY_PATH, &another).await?;
        let saved = (!case.ends_with("none saved")).then(|| signer.clone());
        let saved = saved.as_deref();

        let stopped = own.start(saved, ORIGIN, None).await;
        assert_eq!(code(&stopped).as_deref(), Some("stopped"), "{case}");
        let shown = own.survey(saved).await?;
        assert_eq!(shown.loss.generation, FIRST, "{case}");
        assert_eq!(shown.cut_off, std::slice::from_ref(&app), "{case}");
        let direct = own.host.clone();
        let refused = case.starts_with("refused");
        match case.split(',').next() {
            Some("enroll") => world.unreachable("POST", "/enroll"),
            Some("enrolled") => world.lose_answer("POST", "/enroll"),
            Some("deliver") => world.unreachable("PUT", "/identity"),
            Some("delivered") => world.lose_answer("PUT", "/identity"),
            // The signer's backup and `identity.json`, both written after the delivery.
            Some("files") => world.files().fail_writes(2, false),
            _ => own.through(refuses_each_version),
        }
        let closed = own.start(saved, ORIGIN, Some(shown.loss)).await;
        assert!(
            closed.is_err() && world.faults_left() == 0,
            "{case}: {closed:?}"
        );
        own.host = direct;
        world.files().fail_writes(0, false);

        let sent = world.enrollments_sent();
        let mut first = own.start(saved, ORIGIN, None).await;
        assert_eq!(world.enrollments_sent(), sent, "{case}: {first:?}");
        if refused {
            assert_eq!(code(&first).as_deref(), Some("stopped"), "{case}");
            assert_eq!(at_dispatch(world, &id).await?.generation(), FIRST, "{case}");
            let shown = own.survey(saved).await?;
            assert_eq!(shown.loss.generation, FIRST, "{case}");
            assert_eq!(shown.cut_off, std::slice::from_ref(&app), "{case}");
            first = own.start(saved, ORIGIN, Some(shown.loss)).await;
            assert_eq!(world.enrollments_sent(), sent + 1, "{case}: {first:?}");
        }
        let first = first.map_err(|error| format!("{case}: {error:?}"))?;
        assert_eq!(first.cut_off, std::slice::from_ref(&app), "{case}");
        assert_eq!(first.signer_id, signer, "{case}");
        // The generation the Dispatch refused is left behind.
        started(world, &id, if refused { 3 } else { 2 }, &signer).await?;
        let held = at_dispatch(world, &id).await?;
        assert!(held.listed_cert(&stays).is_some(), "{case}");
        assert!(held.listed_cert(&fixed(app, "app id")?).is_none(), "{case}");

        let (files, sent) = (published(world, &id).await?, world.enrollments_sent());
        let again = own.start(saved, ORIGIN, None).await;
        let again = again.map_err(|error| format!("{case}: {error:?}"))?;
        assert_eq!(again.signer_id, signer, "{case}");
        assert_eq!(at_dispatch(world, &id).await?.hash(), held.hash(), "{case}");
        assert!(published(world, &id).await? == files, "{case}");
        assert_eq!(world.enrollments_sent(), sent, "{case}");
    }
    Ok(())
}

#[test]
fn test_start_account_again_finishes_a_new_start_without_its_loss() {
    run(Backend::Scripted, begun_again_without_its_loss);
    run(Backend::Service, begun_again_without_its_loss);
}

/// The signer holds an alarm on records that are no longer the newest: another phone took over and
/// is gone, or this is a copy that was put back of the device that signed on. The account set up
/// again here ends the alarm. With the ID the wallet saved, a phone that signs now keeps the
/// role. A copy put back is the installation of that ID itself, and signs here under a new one.
async fn past_an_alarm_on_records_left_behind<const N: usize>(
    world: &World,
    names: [&str; N],
) -> TestResult {
    for (case, id) in names.into_iter().zip(identities(world, names).await?) {
        let (own, wallet, saved) = joined(world, &id).await?;
        wallet.shutdown().await?;
        let [shown, _] = published(world, &id).await?;
        let shown = shown.ok_or("no identity.json")?;
        publish_another(world, &id).await?;
        let stopped = own.restore(&saved).await;
        assert_eq!(code(&stopped).as_deref(), Some("stopped"), "{case}");
        publish(world, &id, IDENTITY_PATH, &shown).await?;
        let here = own.device_backup()?;
        if case.starts_with("taken over") {
            Installation::new(world, &id)?.take_over().await?;
        } else {
            own.set_up_again(Some(&saved)).await?;
            own.with_signer(async |signer| Ok(signer.set_record_max_age(Some(86_400)).await?))
                .await?;
        }
        let held = at_dispatch(world, &id).await?;
        let stopped = here.restore(&saved).await;
        assert_eq!(code(&stopped).as_deref(), Some("stopped"), "{case}");

        let saved = case.ends_with("saved").then_some(saved);
        if case == "taken over, saved" {
            let first = here.start(saved.as_deref(), ORIGIN, None).await;
            assert!(matches!(first, Err(WalletError::NotSigner)), "{first:?}");
            let shown = here.survey(saved.as_deref()).await;
            assert!(matches!(shown, Err(WalletError::NotSigner)), "{shown:?}");
            assert_eq!(at_dispatch(world, &id).await?.hash(), held.hash());
            continue;
        }
        let first = here.set_up_again(saved.as_deref()).await;
        let first = first.map_err(|error| format!("{case}: {error:?}"))?;
        assert_ne!(first.signer_id, held.body().signer, "{case}");
        started(world, &id, held.generation() + 1, &first.signer_id).await?;
        here.approve(&here.ask(2).await?).await?;
    }
    Ok(())
}

#[test]
fn test_start_account_again_past_an_alarm_where_another_phone_took_over() {
    for backend in [Backend::Scripted, Backend::Service] {
        run(backend, async |world| {
            past_an_alarm_on_records_left_behind(world, ["taken over", "taken over, saved"]).await
        });
    }
}

#[test]
fn test_start_account_again_past_an_alarm_on_a_copy_put_back() {
    for backend in [Backend::Scripted, Backend::Service] {
        run(backend, async |world| {
            past_an_alarm_on_records_left_behind(world, ["put back", "put back, saved"]).await
        });
    }
}

/// The signer holds that alarm, no loss is given, and a start stopped before the Dispatch took
/// it. At whichever read the next call stops, the one after it finds nothing that holds the new
/// generation back from the Homeserver.
async fn past_an_alarm_with_no_loss_given(world: &World) -> TestResult {
    let names = ["0", "1", "2", "3", "4", "5", "6", "7", "8", "9"];
    for (step, id) in identities(world, names).await?.into_iter().enumerate() {
        let (own, wallet, saved) = joined(world, &id).await?;
        wallet.shutdown().await?;
        publish_another(world, &id).await?;
        let stopped = own.restore(&saved).await;
        assert_eq!(code(&stopped).as_deref(), Some("stopped"), "{step}");
        lose(world, &id, true).await?;
        world.unreachable("PUT", "/identity");
        assert!(own.start(Some(&saved), ORIGIN, None).await.is_err());
        assert_eq!(world.faults_left(), 0, "{step}");

        world.unreachable_after("GET", "/apps", step);
        let mut answer = own.start(Some(&saved), ORIGIN, None).await;
        let stopped = world.faults_left() == 0;
        if answer.is_err() {
            assert!(stopped, "{step}: {answer:?}");
            answer = own.start(Some(&saved), ORIGIN, None).await;
        }
        let first = answer.map_err(|error| format!("{step}: {error:?}"))?;
        started(world, &id, 2, &first.signer_id).await?;
        if !stopped {
            return Ok(());
        }
    }
    Err("no call went through".into())
}

#[test]
fn test_start_account_again_past_an_alarm_with_no_loss_given() {
    run(Backend::Scripted, past_an_alarm_with_no_loss_given);
    run(Backend::Service, past_an_alarm_with_no_loss_given);
}

/// The Dispatch shows an earlier version of the generation the first start gave, or lost that
/// one, while the signer holds an alarm about it. The loss the user confirmed before doesn't
/// cover that one, so the call stops until they confirm the next. For the lost one it waits
/// until the operator says that it stays lost.
async fn past_an_alarm_about_the_new_generation(world: &World) -> TestResult {
    let names = ["held", "met in the call", "lost again"];
    for (case, id) in names.into_iter().zip(identities(world, names).await?) {
        let (mut own, wallet, saved) = joined(world, &id).await?;
        lose(world, &id, false).await?;
        own.start_again(&saved, FIRST).await?;
        if case == "lost again" {
            publish_another(world, &id).await?;
        } else {
            let before = at_dispatch(world, &id).await?.signed().clone();
            own.with_signer(async |signer| Ok(signer.set_record_max_age(Some(86_400)).await?))
                .await?;
            own.through(|inner| Answers {
                inner,
                key: its_key(),
                says: went_back(before),
            });
        }
        if case != "met in the call" {
            for _ in 0..2 {
                let stopped = own.restore(&saved).await;
                assert_eq!(code(&stopped).as_deref(), Some("stopped"), "{case}");
            }
        }
        if case == "lost again" {
            lose(world, &id, false).await?;
            let read = wallet.receive().await;
            assert_eq!(code(&read).as_deref(), Some("dispatch_recovery_required"));
            let enrollments = world.enrollments_sent();
            let waits = own.start_again(&saved, FIRST).await;
            let again = matches!(waits, Err(WalletError::RetryLater { .. }));
            assert!(again, "{waits:?}");
            assert_eq!(world.enrollments_sent(), enrollments);
            Box::pin(world.retire(ORIGIN, &id, 2)).await?;
        }
        let mut first = own.start_again(&saved, FIRST).await;
        if case != "lost again" {
            assert_eq!(
                code(&first).as_deref(),
                Some("stopped"),
                "{case}: {first:?}"
            );
            let shown = own.survey(Some(&saved)).await?;
            assert_eq!(shown.loss.generation, 2, "{case}");
            first = own.start(Some(&saved), ORIGIN, Some(shown.loss)).await;
        }
        let first = first.map_err(|error| format!("{case}: {error:?}"))?;
        started(world, &id, 3, &first.signer_id).await?;
        goes_on(world, &wallet, 3).await?;
        wallet.shutdown().await?;
    }
    Ok(())
}

#[test]
fn test_start_account_again_past_an_alarm_about_the_new_generation() {
    run(Backend::Scripted, past_an_alarm_about_the_new_generation);
    run(Backend::Service, past_an_alarm_about_the_new_generation);
}

/// The Dispatch serves the new generation, and only the Homeserver shows another body of it.
/// The loss the user confirmed before starts nothing over it. They confirm the next one, and an
/// outage meanwhile is no reason for one more: the same call finishes that start.
async fn past_an_alarm_over_a_healthy_account(world: &World) -> TestResult {
    let names = [
        "met in the call",
        "held",
        "unreachable",
        "unsigned",
        "unanswered",
    ];
    for (case, id) in names.into_iter().zip(identities(world, names).await?) {
        let (own, wallet, saved) = joined(world, &id).await?;
        wallet.shutdown().await?;
        lose(world, &id, false).await?;
        own.start_again(&saved, FIRST).await?;
        publish_another(world, &id).await?;
        if case != "met in the call" {
            let stopped = own.restore(&saved).await;
            assert_eq!(code(&stopped).as_deref(), Some("stopped"), "{case}");
        }
        let held = at_dispatch(world, &id).await?;
        let stopped = own.start_again(&saved, FIRST).await;
        assert_eq!(code(&stopped).as_deref(), Some("stopped"), "{case}");
        assert_eq!(at_dispatch(world, &id).await?.hash(), held.hash(), "{case}");
        let shown = own.survey(Some(&saved)).await?;
        assert_eq!(shown.loss.generation, 2, "{case}");
        if !["met in the call", "held"].contains(&case) {
            match case {
                "unreachable" => world.unreachable("PUT", "/identity"),
                "unsigned" => world.refuse("PUT", "/identity", 503, "refused"),
                _ => world.lose_answer("PUT", "/identity"),
            }
            let loss = Some(shown.loss.clone());
            let stopped = own.start(Some(&saved), ORIGIN, loss).await;
            assert!(
                matches!(
                    stopped,
                    Err(WalletError::RetryLater { .. } | WalletError::OutcomeUnknown { .. })
                ),
                "{case}: {stopped:?}"
            );
            assert_eq!(world.faults_left(), 0, "{case}");
        }
        let first = own.start(Some(&saved), ORIGIN, Some(shown.loss)).await;
        let first = first.map_err(|error| format!("{case}: {error:?}"))?;
        started(world, &id, 3, &first.signer_id).await?;
    }
    Ok(())
}

#[test]
fn test_start_account_again_never_takes_an_alarm_for_a_loss() {
    run(Backend::Scripted, past_an_alarm_over_a_healthy_account);
    run(Backend::Service, past_an_alarm_over_a_healthy_account);
}

impl Installation<'_> {
    /// Have this device's signer hold an alarm about the Dispatch, which showed an earlier version
    /// for a while and is well again. With `another` it holds one about the Homeserver first.
    async fn alarmed_by_the_dispatch(&mut self, saved: &[u8], another: bool) -> TestResult {
        let (world, id) = (self.world, self.id);
        let app = self.approve_unjoined(7).await?;
        let before = at_dispatch(world, id).await?.signed().clone();
        self.with_signer(async |signer| Ok(signer.set_record_max_age(Some(43_200)).await?))
            .await?;
        let [shown, _] = published(world, id).await?;
        if another {
            publish_another(world, id).await?;
            let stopped = self.restore(saved).await;
            assert_eq!(code(&stopped).as_deref(), Some("stopped"));
            publish(world, id, IDENTITY_PATH, &shown.ok_or("none")?).await?;
        }
        let direct = self.host.clone();
        self.through(|inner| Answers {
            inner,
            key: its_key(),
            says: went_back(before),
        });
        if another {
            // The user removes an app meanwhile, for which the Dispatch is read under an alarm too.
            let secret = id.key().secret_bytes().into();
            let _ = self.host.revoke_app(secret, app.into()).await;
        } else {
            let stopped = self.restore(saved).await;
            assert_eq!(code(&stopped).as_deref(), Some("stopped"));
        }
        self.host = direct;
        let sources = self
            .with_signer(async |signer| {
                let source = |alert: &Alert| match alert {
                    Alert::Rollback { source, .. } | Alert::Equivocation { source, .. } => {
                        Some(*source)
                    }
                    _ => None,
                };
                Ok(signer
                    .alerts()
                    .iter()
                    .filter_map(source)
                    .collect::<Vec<_>>())
            })
            .await?;
        let homeserver = another.then_some(Source::Homeserver);
        let told: Vec<_> = homeserver.into_iter().chain([Source::Dispatch]).collect();
        assert_eq!(sources, told);
        Ok(())
    }
}

/// The signer holds two alarms from before, the second about a Dispatch that is well again. The
/// account set up again ends both.
async fn past_two_alarms(world: &World) -> TestResult {
    let names = ["well", "taken over", "taken over, saved"];
    for (case, id) in names.into_iter().zip(identities(world, names).await?) {
        let (mut own, wallet, saved) = joined(world, &id).await?;
        wallet.shutdown().await?;
        own.alarmed_by_the_dispatch(&saved, true).await?;
        let mut signer = saved.clone();
        if case != "well" {
            signer = Installation::new(world, &id)?.take_over().await?;
        }
        let saved = (case != "taken over").then_some(saved);
        if case == "taken over, saved" {
            let first = own.start(saved.as_deref(), ORIGIN, None).await;
            assert!(matches!(first, Err(WalletError::NotSigner)), "{first:?}");
            started(world, &id, FIRST, &signer).await?;
            continue;
        }
        let first = own.set_up_again(saved.as_deref()).await;
        let first = first.map_err(|error| format!("{case}: {error:?}"))?;
        assert!(case != "taken over" || first.signer_id != signer, "{case}");
        started(world, &id, 2, &first.signer_id).await?;
    }
    Ok(())
}

#[test]
fn test_start_account_again_past_two_alarms() {
    run(Backend::Scripted, past_two_alarms);
    run(Backend::Service, past_two_alarms);
}

/// The alarm from before about a Dispatch that is well again can't be cleared: the device's store
/// fails, which is the answer, and the same call goes on once it works. Or a step beside the alarm
/// doesn't read, so that no signer opens there, and the account set up again replaces it.
async fn with_an_alarm_that_stays(world: &World) -> TestResult {
    let names = ["store", "damaged"];
    for (case, id) in names.into_iter().zip(identities(world, names).await?) {
        let (mut own, wallet, saved) = joined(world, &id).await?;
        wallet.shutdown().await?;
        own.alarmed_by_the_dispatch(&saved, false).await?;
        let loss = AccountLoss {
            generation: at_dispatch(world, &id).await?.generation(),
            ..loss(FIRST)
        };
        if case == "store" {
            DeviceStore::keep_signer_alert(own.root.path(), "Rollback", true);
            let stopped = own.start(Some(&saved), ORIGIN, Some(loss.clone())).await;
            assert!(
                matches!(stopped, Err(WalletError::Storage { .. })),
                "{stopped:?}"
            );
            DeviceStore::keep_signer_alert(own.root.path(), "Rollback", false);
        } else {
            own.damage_flow()?;
            let stopped = own.restore(&saved).await;
            assert_eq!(code(&stopped).as_deref(), Some("stopped"), "{stopped:?}");
        }
        let first = own.start(Some(&saved), ORIGIN, Some(loss)).await?;
        assert_eq!(first.records_replaced, case == "damaged", "{case}");
        started(world, &id, 2, &first.signer_id).await?;
    }
    Ok(())
}

#[test]
fn test_start_account_again_never_on_an_alarm_that_stays() {
    run(Backend::Scripted, with_an_alarm_that_stays);
    run(Backend::Service, with_an_alarm_that_stays);
}

/// What a newer version of the signer wrote, this device's records or the backup on the
/// Homeserver, answers `UpdateRequired`, and nothing changes: the updated app starts the
/// account again (Dispatch spec 12.8).
async fn over_a_newer_signer(world: &World) -> TestResult {
    let names = ["records", "backup"];
    for (case, id) in names.into_iter().zip(identities(world, names).await?) {
        let (own, wallet, saved) = joined(world, &id).await?;
        wallet.shutdown().await?;
        let files = published(world, &id).await?;
        let backup = files[1].as_deref().ok_or("no signer backup")?;
        let new_phone = case == "backup";
        let here = if new_phone {
            let later = later_backup(&id, backup)?;
            publish(world, &id, SIGNER_BACKUP_PATH, &later).await?;
            Installation::new(world, &id)?
        } else {
            own.set_state("$.v", "2")?;
            own
        };
        lose(world, &id, false).await?;
        let (shown, records) = (published(world, &id).await?, here.signer_records()?);
        let refused = here.start_again(&saved, FIRST).await;
        assert!(
            matches!(refused, Err(WalletError::UpdateRequired)),
            "{case}: {refused:?}"
        );
        assert!(published(world, &id).await? == shown, "{case}");
        assert!(here.signer_records()? == records, "{case}");

        // The version that wrote it goes on.
        if new_phone {
            publish(world, &id, SIGNER_BACKUP_PATH, backup).await?;
        } else {
            here.set_state("$.v", "1")?;
        }
        let first = here.start_again(&saved, FIRST).await?;
        started(world, &id, 2, &first.signer_id).await?;
    }
    Ok(())
}

#[test]
fn test_start_account_again_asks_for_an_update_where_a_newer_signer_wrote() {
    run(Backend::Scripted, over_a_newer_signer);
    run(Backend::Service, over_a_newer_signer);
}

/// This device holds a note that its signer records were replaced, and can't clear it yet: the
/// answer still names the app the start disconnected, which no later one does. Another phone had
/// connected that app, and only its lost backup held the app's certificate.
async fn past_a_note_that_stays(world: &World) -> TestResult {
    let [id] = identities(world, ["note"]).await?;
    let (own, wallet, saved) = joined(world, &id).await?;
    wallet.shutdown().await?;
    own.damage()?;
    DeviceStore::keep_signer_alert(own.root.path(), "RecordsReplaced", true);
    assert!(own.restored(&saved).await?.records_replaced);
    let phone = Installation::new(world, &id)?;
    phone.take_over().await?;
    let wallet = phone.join(phone.ask(2).await?).await?;
    let app = wallet.app_id().await?;
    wallet.shutdown().await?;
    world.files().remove(id.public(), SIGNER_BACKUP_PATH);
    lose(world, &id, false).await?;

    let told = own.start(None, ORIGIN, Some(loss(FIRST))).await?;
    assert!(told.records_replaced);
    assert_eq!(told.cut_off, [app]);
    started(world, &id, 2, &told.signer_id).await?;
    DeviceStore::keep_signer_alert(own.root.path(), "RecordsReplaced", false);
    for replaced in [true, false] {
        let later = own.start_again(&told.signer_id, FIRST).await?;
        assert_eq!(later.signer_id, told.signer_id);
        assert_eq!(later.records_replaced, replaced);
        assert!(later.cut_off.is_empty());
    }
    Ok(())
}

#[test]
fn test_start_account_again_never_loses_its_answer_to_a_note() {
    run(Backend::Scripted, past_a_note_that_stays);
    run(Backend::Service, past_a_note_that_stays);
}

/// The Homeserver's copy disagreed about the wallet when the files were read, and was right again
/// before this device signed, so the wallet stays connected. The answer doesn't name it, also
/// where the note about replaced records can't be cleared then.
async fn names_no_app_that_stays_listed(world: &World) -> TestResult {
    let names = ["cleared", "kept"];
    for (case, id) in names.into_iter().zip(identities(world, names).await?) {
        let (mut own, wallet, saved) = joined(world, &id).await?;
        let app: [u8; 16] = fixed(wallet.app_id().await?, "app id")?;
        wallet.shutdown().await?;
        own.damage()?;
        if case == "kept" {
            DeviceStore::keep_signer_alert(own.root.path(), "RecordsReplaced", true);
        }
        assert!(own.restored(&saved).await?.records_replaced, "{case}");

        let [right, _] = published(world, &id).await?;
        let right = right.ok_or("no copy")?;
        let mut body = at_dispatch(world, &id).await?.body().clone();
        let listed = body.apps.iter_mut().find(|listed| app == listed.app_id);
        listed.ok_or("the wallet isn't listed")?.cert = [7; 32];
        let another = serde_json::to_vec(IdentityDoc::sign(id.key(), body)?.signed())?;
        publish(world, &id, IDENTITY_PATH, &another).await?;
        assert_eq!(own.survey(Some(&saved)).await?.cut_off, [app], "{case}");
        let (files, public) = (world.files().clone(), id.public());
        own.through(|inner| Answers {
            inner,
            key: its_key(),
            says: move |_: &Request| {
                files.put(public, IDENTITY_PATH, right.clone());
                None
            },
        });

        let first = own.start(Some(&saved), ORIGIN, None).await;
        let first = first.map_err(|error| format!("{case}: {error:?}"))?;
        assert_eq!(first.records_replaced, case == "kept", "{case}");
        let held = at_dispatch(world, &id).await?;
        assert!(held.listed_cert(&app).is_some(), "{case}");
        assert!(first.cut_off.is_empty(), "{case}: {:?}", first.cut_off);
    }
    Ok(())
}

#[test]
fn test_start_account_again_names_no_app_that_stays_listed() {
    run(Backend::Scripted, names_no_app_that_stays_listed);
    run(Backend::Service, names_no_app_that_stays_listed);
}

/// No copy of the wallet's certificate is left, so the start disconnects it, and the Dispatch
/// can't be reached for that at once. The answer names the wallet all the same: the call that
/// finishes the removal later doesn't.
async fn names_an_app_it_could_not_remove_yet(world: &World) -> TestResult {
    let [id] = identities(world, ["removal"]).await?;
    let (_own, wallet, _) = joined(world, &id).await?;
    let app = wallet.app_id().await?;
    world.files().remove(id.public(), SIGNER_BACKUP_PATH);
    lose(world, &id, false).await?;
    let phone = Installation::new(world, &id)?;
    let listed = async || {
        let held = at_dispatch(world, &id).await?;
        TestResult::Ok(held.listed_cert(&fixed(app.clone(), "app id")?).is_some())
    };
    for _ in 0..3 {
        world.unreachable("POST", "/revoke");
    }
    let first = phone.start(None, ORIGIN, Some(loss(FIRST))).await?;
    assert_eq!(world.faults_left(), 0);
    assert!(listed().await?);
    assert_eq!(first.cut_off, std::slice::from_ref(&app));
    phone.at_start().await?;
    assert!(!listed().await?);
    let read = wallet.receive().await;
    assert_eq!(code(&read).as_deref(), Some("app_removed"));
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_start_account_again_names_an_app_it_could_not_remove_yet() {
    run(Backend::Scripted, names_an_app_it_could_not_remove_yet);
    run(Backend::Service, names_an_app_it_could_not_remove_yet);
}

/// The start that revokes the wallet stops at its delivery, and the next call reaches the
/// Dispatch at once or only when it sends the delivery once more. Its answer names the wallet
/// either way, also where the version that removes it waits for the signer's next run.
async fn names_an_app_a_stopped_start_revoked(world: &World) -> TestResult {
    let names = ["at once", "once more"];
    for (case, id) in names.into_iter().zip(identities(world, names).await?) {
        let (_own, wallet, _) = joined(world, &id).await?;
        let app = wallet.app_id().await?;
        world.files().remove(id.public(), SIGNER_BACKUP_PATH);
        lose(world, &id, false).await?;
        let phone = Installation::new(world, &id)?;
        let start = async || phone.start(None, ORIGIN, Some(loss(FIRST))).await;
        world.unreachable("PUT", "/identity");
        let stopped = start().await;
        assert!(
            stopped.is_err() && world.faults_left() == 0,
            "{case}: {stopped:?}"
        );
        if case == "once more" {
            world.unreachable("PUT", "/identity");
        }
        let first = start().await?;
        assert_eq!(world.faults_left(), 0, "{case}");
        let listed = async || {
            let held = at_dispatch(world, &id).await?;
            TestResult::Ok(held.listed_cert(&fixed(app.clone(), "app id")?).is_some())
        };
        assert_eq!(listed().await?, case == "once more", "{case}");
        assert_eq!(first.cut_off, std::slice::from_ref(&app), "{case}");
        phone.at_start().await?;
        assert!(!listed().await?, "{case}");
        let [_, backup] = published(world, &id).await?;
        assert!(backup.is_some(), "{case}");
        let read = wallet.receive().await;
        assert_eq!(code(&read).as_deref(), Some("app_removed"), "{case}");
        wallet.shutdown().await?;
    }
    Ok(())
}

#[test]
fn test_start_account_again_names_an_app_a_stopped_start_revoked() {
    run(Backend::Scripted, names_an_app_a_stopped_start_revoked);
    run(Backend::Service, names_an_app_a_stopped_start_revoked);
}

/// Another installation approved an app, and this device's records took that version up without
/// the app's certificate. The start doesn't name the app: it keeps it, or the user had removed it
/// there since.
async fn names_no_app_that_another_approved(world: &World) -> TestResult {
    let names = ["kept", "removed"];
    for (case, id) in names.into_iter().zip(identities(world, names).await?) {
        let (own, wallet, _) = joined(world, &id).await?;
        wallet.shutdown().await?;
        let ring = Installation::new(world, &id)?;
        ring.take_over().await?;
        let other = ring.join(ring.ask(2).await?).await?;
        let app: [u8; 16] = fixed(other.app_id().await?, "app id")?;
        other.shutdown().await?;
        own.at_start().await?;
        own.with_signer(async |signer| {
            let apps = signer.apps()?;
            let app = apps.iter().find(|a| a.app_id == app).ok_or("not listed")?;
            assert_eq!(app.standing, AppStanding::Listed, "{case}");
            assert!(app.listed_cert.is_some() && app.cert.is_none(), "{case}");
            Ok(())
        })
        .await?;
        if case == "removed" {
            ring.with_signer(async |signer| {
                let confirmed = UserConfirmed::shown_and_confirmed();
                signer.revoke(app, None, confirmed).await?;
                Ok(())
            })
            .await?;
        }
        lose(world, &id, true).await?;
        let first = own.sign_again().await?;
        let held = at_dispatch(world, &id).await?;
        assert_eq!(held.listed_cert(&app).is_some(), case == "kept", "{case}");
        assert!(first.cut_off.is_empty(), "{case}: {:?}", first.cut_off);
    }
    Ok(())
}

#[test]
fn test_start_account_again_names_no_app_that_another_approved() {
    run(Backend::Scripted, names_no_app_that_another_approved);
    run(Backend::Service, names_no_app_that_another_approved);
}

/// The start that stopped is taken by the Dispatch, which loses it again before it takes the
/// next version, the one that removes the wallet whose certificate is gone. The same call makes
/// another start at once, over the version it has just signed. So it does where it had restored
/// the signer first, whose new ID the app can't have saved yet, and it names that wallet.
async fn past_a_loss_met_on_the_way(world: &World) -> TestResult {
    let names = ["a start", "a restore"];
    for (case, id) in names.into_iter().zip(identities(world, names).await?) {
        let (own, wallet, saved) = joined(world, &id).await?;
        let app = wallet.app_id().await?;
        lose(world, &id, false).await?;
        let mut phone = Installation::new(world, &id)?;
        let saved = if case == "a restore" {
            own.start_again(&saved, FIRST).await?;
            Some(saved)
        } else {
            None
        };
        world.files().remove(id.public(), SIGNER_BACKUP_PATH);
        if saved.is_none() {
            world.unreachable("PUT", "/identity");
            let stopped = phone.start(None, ORIGIN, Some(loss(FIRST))).await;
            assert!(stopped.is_err() && world.faults_left() == 0, "{case}");
        }

        let (versions, enrolled) = (AtomicU32::new(0), AtomicBool::new(false));
        phone.through(|inner| Answers {
            inner,
            key: its_key(),
            says: move |request: &Request| {
                let path = request.path_and_query.as_str();
                if request.method == "PUT" && path.ends_with("/identity") {
                    versions.fetch_add(1, Ordering::SeqCst);
                }
                let removes = versions.load(Ordering::SeqCst) > 1;
                if removes && path.ends_with("/enroll") {
                    enrolled.store(true, Ordering::SeqCst);
                }
                let lost = removes && !enrolled.load(Ordering::SeqCst);
                let notice = RecoveryNotice {
                    generation: 2,
                    reason: NoticeReason::Behind,
                    permanent: true,
                };
                (lost && !path.ends_with("/account"))
                    .then(|| (503, refusal("recovery_required", notice.to_current())))
            },
        });
        let told = Some(loss(FIRST));
        let first = phone.start(saved.as_deref(), ORIGIN, told).await;
        let first = first.map_err(|error| format!("{case}: {error:?}"))?;
        assert_eq!(first.cut_off, [app], "{case}");
        started(world, &id, 3, &first.signer_id).await?;
        let read = wallet.receive().await;
        assert_eq!(code(&read).as_deref(), Some("app_removed"), "{case}");
        wallet.shutdown().await?;
    }
    Ok(())
}

#[test]
fn test_start_account_again_past_a_loss_met_on_the_way() {
    run(Backend::Scripted, past_a_loss_met_on_the_way);
    run(Backend::Service, past_a_loss_met_on_the_way);
}

/// The Dispatch loses the account again before the wallet read the first start: that start is
/// lost too, so the call makes another one instead of answering that it is done. So it does
/// where the Dispatch lost all it knew of the account, and then answers that it doesn't host it.
/// While the operator may still bring that start back, nothing changes, also where every copy of
/// `identity.json` is from before it.
async fn after_a_second_loss(world: &World) -> TestResult {
    let cases = [
        (false, false, false),
        (false, true, false),
        (false, true, true),
        (true, false, false),
        (true, true, false),
    ];
    let names = ["one", "two", "three", "four", "five"];
    for ((all, new_phone, older), id) in cases.into_iter().zip(identities(world, names).await?) {
        let case = format!("all {all}, new phone {new_phone}, older copies {older}");
        let (own, wallet, saved) = joined(world, &id).await?;
        let before = published(world, &id).await?;
        lose(world, &id, false).await?;
        own.start_again(&saved, FIRST).await?;
        if all {
            Box::pin(world.lose_mark(ORIGIN, &id)).await?;
        }
        lose(world, &id, false).await?;
        let here = if new_phone {
            Installation::new(world, &id)?
        } else {
            own.damage()?;
            own
        };
        if older {
            for (path, file) in [IDENTITY_PATH, SIGNER_BACKUP_PATH].into_iter().zip(before) {
                publish(world, &id, path, &file.ok_or("no file")?).await?;
            }
        }
        if !all {
            let (files, records) = (published(world, &id).await?, here.signer_records()?);
            let enrollments = world.enrollments_sent();
            for _ in 0..2 {
                let waits = here.start_again(&saved, FIRST).await;
                let again = matches!(waits, Err(WalletError::RetryLater { .. }));
                assert!(again, "{case}: {waits:?}");
            }
            assert_eq!(world.enrollments_sent(), enrollments, "{case}");
            assert!(published(world, &id).await? == files, "{case}");
            // Where the copies show that start, the signer is restored here first, and the next
            // call goes on from that.
            if older {
                assert_eq!(here.signer_records()?, records, "{case}");
            }
            Box::pin(world.retire(ORIGIN, &id, 2)).await?;
        }
        if older {
            // From those copies, each call gets one generation further.
            let waits = here.start_again(&saved, FIRST).await;
            let again = matches!(waits, Err(WalletError::RetryLater { .. }));
            assert!(again, "{case}: {waits:?}");
        }
        let first = here.start_again(&saved, FIRST).await;
        let first = first.map_err(|error| format!("{case}: {error:?}"))?;
        assert_eq!(first.records_replaced, !new_phone, "{case}");
        started(world, &id, 3, &first.signer_id).await?;
        goes_on(world, &wallet, 3).await?;
        wallet.shutdown().await?;
    }
    Ok(())
}

#[test]
fn test_start_account_again_after_a_second_loss() {
    run(Backend::Scripted, after_a_second_loss);
    run(Backend::Service, after_a_second_loss);
}

/// In an outage nothing changes, and the call says to try again.
async fn in_an_outage(world: &World) -> TestResult {
    let [id] = identities(world, ["outage"]).await?;
    let (own, wallet, saved) = joined(world, &id).await?;
    wallet.shutdown().await?;
    world.lose_dispatch(ORIGIN);
    let files = published(world, &id).await?;
    let phone = Installation::new(world, &id)?;
    for here in [&own, &phone] {
        let records = here.signer_records()?;
        let refused = here.start_again(&saved, FIRST).await;
        assert!(
            matches!(refused, Err(WalletError::RetryLater { .. })),
            "{refused:?}"
        );
        assert_eq!(here.signer_records()?, records);
        assert!(published(world, &id).await? == files);
    }
    Ok(())
}

#[test]
fn test_start_account_again_changes_nothing_in_an_outage() {
    run(Backend::Scripted, in_an_outage);
    run(Backend::Service, in_an_outage);
}

/// The way to the Dispatch, on which `arrives` makes what the wallet gets of each answer.
struct Arrives<F> {
    inner: Arc<dyn Transport>,
    arrives: F,
}

impl<F> Transport for Arrives<F>
where
    F: Fn(&Request, Response) -> Result<Response, TransportError> + Send + Sync,
{
    fn sleep(&self, ms: u64) -> BoxFuture<'static, ()> {
        self.inner.sleep(ms)
    }

    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        Box::pin(async move {
            let answer = self.inner.send(request.clone()).await?;
            (self.arrives)(&request, answer)
        })
    }
}

/// The survey only reads, so whichever answer of the Dispatch never comes, the call is one to
/// make again, never one that may have taken effect.
async fn surveyed_without_an_answer(world: &World) -> TestResult {
    let [id] = identities(world, ["unanswered"]).await?;
    let (_own, wallet, saved) = joined(world, &id).await?;
    wallet.shutdown().await?;
    let (held, files) = (at_dispatch(world, &id).await?, published(world, &id).await?);
    let lost = Arc::new(Mutex::new(Vec::new()));
    for nth in 0..10 {
        let mut phone = Installation::new(world, &id)?;
        let (asked, paths) = (AtomicU32::new(0), lost.clone());
        phone.through(|inner| Arrives {
            inner,
            arrives: move |request: &Request, answer| {
                if asked.fetch_add(1, Ordering::SeqCst) != nth {
                    return Ok(answer);
                }
                paths.lock().unwrap().push(request.path_and_query.clone());
                Err(TransportError::Timeout)
            },
        });
        let shown = phone.survey(Some(&saved)).await;
        assert_eq!(at_dispatch(world, &id).await?.hash(), held.hash());
        assert!(published(world, &id).await? == files);
        let lost = lost.lock().unwrap().clone();
        if lost.len() <= nth as usize {
            assert_eq!(shown?.loss.generation, FIRST);
            // What the signer read, and the wallet's own question after it.
            let of = |path| lost.iter().filter(|lost| lost.ends_with(path)).count();
            assert!(of("/apps") > 1 && of("/account") > 0, "{lost:?}");
            return Ok(());
        }
        assert!(
            matches!(shown, Err(WalletError::RetryLater { .. })),
            "{lost:?}: {shown:?}"
        );
    }
    Err("no survey went through".into())
}

#[test]
fn test_survey_account_start_without_an_answer_is_one_to_make_again() {
    run(Backend::Scripted, surveyed_without_an_answer);
    run(Backend::Service, surveyed_without_an_answer);
}

/// A refusal the Dispatch signed did come, so the survey answers what it says: a code this
/// version doesn't know, or the delay of one given before the request's body was read.
async fn surveyed_over_a_refusal(world: &World) -> TestResult {
    let [id] = identities(world, ["refused"]).await?;
    let (_own, wallet, saved) = joined(world, &id).await?;
    wallet.shutdown().await?;
    let unknown = Some("of_a_later_version");
    let cases = [
        (
            409,
            "of_a_later_version",
            true,
            "dispatch_unknown_refusal",
            unknown,
            None,
        ),
        (429, "rate_limited", false, "body_unread", None, Some(7_000)),
    ];
    for (status, refused, read, told, service_code, delay) in cases {
        let mut phone = Installation::new(world, &id)?;
        let asked = AtomicU32::new(0);
        phone.through(|inner| Arrives {
            inner,
            arrives: move |request: &Request, mut answer: Response| {
                // The signer reads the apps first, and the wallet asks after it.
                if request.path_and_query.ends_with("/apps")
                    && asked.fetch_add(1, Ordering::SeqCst) == 1
                {
                    let mut body = refusal(refused, json!(null));
                    if let Some(delay) = delay {
                        body["retry_after"] = json!(delay / 1_000);
                    }
                    (answer.status, answer.body) = (status, serde_json::to_vec(&body).unwrap());
                    sign(&its_key(), request, read, &mut answer);
                }
                Ok(answer)
            },
        });
        let shown = phone.survey(Some(&saved)).await;
        let Err(WalletError::OutcomeUnknown { failure }) = &shown else {
            return Err(format!("{refused}: {shown:?}").into());
        };
        assert_eq!(failure.code(), told);
        assert_eq!(failure.service_code().as_deref(), service_code, "{refused}");
        assert_eq!(failure.retry_after_ms(), delay, "{refused}");
    }
    Ok(())
}

#[test]
fn test_survey_account_start_answers_a_refusal_as_it_came() {
    run(Backend::Scripted, surveyed_over_a_refusal);
    run(Backend::Service, surveyed_over_a_refusal);
}

/// The wallet stopped over what the Dispatch showed, which still serves the account: only the
/// loss the wallet answered tells that a start is needed, and that it was made.
async fn while_the_dispatch_serves(world: &World) -> TestResult {
    let [id] = identities(world, ["serving"]).await?;
    let (own, wallet, saved) = joined(world, &id).await?;
    raise_alarm(&wallet).await?;
    for _ in 0..2 {
        let first = own.start_again(&saved, FIRST).await?;
        assert_eq!(first.signer_id, saved);
        started(world, &id, 2, &saved).await?;
    }
    goes_on(world, &wallet, 2).await?;
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_start_account_again_after_contradicting_data() {
    run(Backend::Scripted, while_the_dispatch_serves);
    run(Backend::Service, while_the_dispatch_serves);
}

#[tokio::test]
async fn test_start_account_again_refuses_unusable_input() -> TestResult {
    let world = World::start(Backend::Scripted)?.ok_or("no world")?;
    let id = world.identity("input")?;
    let own = Installation::new(&world, &id)?;
    let secret = || id.key().secret_bytes().to_vec();
    let elsewhere = AccountLoss {
        dispatch_origin: "http://not-https.example".into(),
        ..loss(FIRST)
    };
    let plain = "http://not-https.example";
    let told = || Some(loss(FIRST));
    for (secret, signer_id, origin, loss, named) in [
        (vec![1; 31], None, ORIGIN, told(), "identity secret"),
        (secret(), Some(vec![1; 15]), ORIGIN, told(), "signer id"),
        (secret(), None, plain, None, "dispatch origin"),
        (secret(), None, plain, told(), "dispatch origin"),
        (secret(), None, ORIGIN, Some(elsewhere), "dispatch origin"),
    ] {
        let refused = own
            .host
            .start_account_again(secret, signer_id, origin.into(), loss)
            .await;
        assert!(
            matches!(&refused, Err(WalletError::InvalidInput { field }) if field == named),
            "{refused:?}"
        );
    }
    world.close().await?;
    Ok(())
}

/// What the Dispatch still knows of an account it lost.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Left {
    /// Its mark, and the operator's word that the data stays lost.
    Retired,
    /// Nothing: it answers that it doesn't host the account.
    Nothing,
}

async fn lose_all_but(world: &World, id: &TestIdentity, left: Left) -> TestResult {
    if left == Left::Nothing {
        Box::pin(world.lose_mark(ORIGIN, id)).await?;
    }
    lose(world, id, left == Left::Retired).await
}

/// The code of a failure.
fn code<T>(answer: &Result<T, WalletError>) -> Option<String> {
    Some(answer.as_ref().err()?.failure()?.code())
}

/// The phone that signed is lost, and so is the account. A new phone holds the identity key
/// only: the user's tap starts the account again there. A wallet joins and pays. The lost phone,
/// once found, no longer signs.
async fn with_a_lost_phone(world: &World, left: Left, backup: bool) -> TestResult {
    let [id] = identities(world, ["buyer"]).await?;
    let (lost, before, saved) = joined(world, &id).await?;
    if !backup {
        world.files().remove(id.public(), SIGNER_BACKUP_PATH);
    }
    lose_all_but(world, &id, left).await?;

    let phone = Installation::new(world, &id)?;
    let first = phone.sign_again().await?;
    assert_ne!(first.signer_id, saved);
    started(world, &id, 2, &first.signer_id).await?;

    let wallet = phone.join(phone.ask(2).await?).await?;
    let account = Account::open(phone.root.path(), world.clock().clone());
    let mut shop = Box::pin(reconcile::shop(world, &wallet)).await?;
    // The wallet joined after the loss, so its doubt runs from its first answer.
    world.advance_ms(41 * 60_000);
    while Box::pin(shop.receive(None)).await?.report.more {}
    let new = asked_by(&mut shop, &id, &wallet, "new").await?;
    let refused = pay(&wallet, &new, Vec::new()).await?;
    assert!(
        refused.is_none(),
        "{left:?}, signer backup {backup}: {refused:?}"
    );
    assert_eq!(account.count(), 1);
    wallet.shutdown().await?;

    let held = at_dispatch(world, &id).await?;
    for (call, refused) in [
        ("start", lost.start_again(&saved, FIRST).await),
        ("ask", lost.start(Some(&saved), ORIGIN, None).await),
    ] {
        assert!(
            matches!(refused, Err(WalletError::NotSigner)),
            "{left:?}, signer backup {backup}, {call}: {refused:?}"
        );
    }
    assert_eq!(at_dispatch(world, &id).await?.hash(), held.hash());
    // Its wallet goes on as an app of the identity, which only the signer's backup still names.
    if backup {
        assert!(first.cut_off.is_empty(), "{left:?}");
        goes_on(world, &before, 2).await?;
    } else {
        assert_eq!(first.cut_off, [before.app_id().await?], "{left:?}");
        let read = before.receive().await;
        assert_eq!(code(&read).as_deref(), Some("app_removed"), "{left:?}");
    }
    before.shutdown().await?;
    Ok(())
}

#[test]
fn test_start_account_again_with_a_lost_phone() {
    for backend in [Backend::Scripted, Backend::Service] {
        run(backend, async |world: &World| {
            with_a_lost_phone(world, Left::Retired, true).await
        });
        run(backend, async |world: &World| {
            with_a_lost_phone(world, Left::Retired, false).await
        });
        run(backend, async |world: &World| {
            with_a_lost_phone(world, Left::Nothing, true).await
        });
        run(backend, async |world: &World| {
            with_a_lost_phone(world, Left::Nothing, false).await
        });
    }
}

/// With no saved ID, a start that stopped at any step is finished by the same call, again with
/// none, on the device that began it or on another one: there is one new generation in all.
async fn stopped_with_no_saved_id(world: &World) -> TestResult {
    let mut cases = Vec::new();
    for left in [Left::Retired, Left::Nothing] {
        for elsewhere in [false, true] {
            for step in ["enroll", "enrolled", "deliver", "delivered", "files"] {
                let id = world.identity(&format!("{left:?} {elsewhere} {step}"))?;
                cases.push((left, elsewhere, step, id));
            }
        }
    }
    let ids: Vec<_> = cases.iter().map(|(.., id)| id).collect();
    world.add_dispatch(ORIGIN, &ids).await?;
    for (left, elsewhere, step, id) in &cases {
        let case = format!("{left:?}, elsewhere {elsewhere}, {step}");
        let (_own, wallet, saved) = joined(world, id).await?;
        wallet.shutdown().await?;
        lose_all_but(world, id, *left).await?;
        let phone = Installation::new(world, id)?;
        match *step {
            "enroll" => world.unreachable("POST", "/enroll"),
            "enrolled" => world.lose_answer("POST", "/enroll"),
            "deliver" => world.unreachable("PUT", "/identity"),
            "delivered" => world.lose_answer("PUT", "/identity"),
            _ => world.files().fail_writes(2, false),
        }
        let stopped = phone.sign_again().await;
        assert!(
            stopped.is_err() && world.faults_left() == 0,
            "{case}: {stopped:?}"
        );
        let here = if *elsewhere {
            Installation::new(world, id)?
        } else {
            phone
        };
        let first = here.sign_again().await;
        let first = first.map_err(|error| format!("{case}: {error:?}"))?;
        assert_ne!(first.signer_id, saved, "{case}");
        assert_eq!(at_dispatch(world, id).await?.generation(), 2, "{case}");
        started(world, id, 2, &first.signer_id).await?;
        assert_eq!(here.sign_again().await?.signer_id, first.signer_id);
        started(world, id, 2, &first.signer_id).await?;
    }
    Ok(())
}

#[test]
fn test_start_account_again_finishes_a_start_with_no_saved_id() {
    run(Backend::Scripted, stopped_with_no_saved_id);
    run(Backend::Service, stopped_with_no_saved_id);
}

/// With no loss given, only a signed answer that the account is gone starts it again: not a
/// notice its operator may still clear, nor an answer that is missing or that no key signs, nor
/// an outage. An account its Dispatch serves is only signed for here.
async fn only_on_a_signed_loss(world: &World) -> TestResult {
    let names = ["served", "notice", "unsigned", "unanswered", "outage"];
    for (case, id) in names.into_iter().zip(identities(world, names).await?) {
        let (own, wallet, saved) = joined(world, &id).await?;
        wallet.shutdown().await?;
        let phone = Installation::new(world, &id)?;
        if case == "served" {
            let here = phone.sign_again().await?;
            assert_ne!(here.signer_id, saved);
            started(world, &id, FIRST, &here.signer_id).await?;
            continue;
        }
        let (files, enrollments) = (published(world, &id).await?, world.enrollments_sent());
        for (here, id_saved) in [(&own, Some(&saved)), (&phone, None)] {
            match case {
                "notice" if id_saved.is_some() => lose(world, &id, false).await?,
                // The survey reads the apps too.
                "unsigned" => {
                    world.refuse("GET", "/apps", 404, "not_found");
                    world.refuse("GET", "/apps", 404, "not_found");
                }
                "unanswered" => world.unreachable_after("GET", "/apps", 1),
                "outage" if id_saved.is_some() => world.lose_dispatch(ORIGIN),
                _ => {}
            }
            let records = here.signer_records()?;
            let refused = here.start(id_saved.map(Vec::as_slice), ORIGIN, None).await;
            assert_eq!(world.faults_left(), 0, "{case}");
            if case == "notice" {
                let told = code(&refused);
                assert_eq!(told.as_deref(), Some("dispatch_recovery_required"));
            } else {
                assert!(
                    matches!(
                        refused,
                        Err(WalletError::RetryLater { .. } | WalletError::OutcomeUnknown { .. })
                    ),
                    "{case}: {refused:?}"
                );
            }
            assert_eq!(here.signer_records()?, records, "{case}");
            assert!(published(world, &id).await? == files, "{case}");
            assert_eq!(world.enrollments_sent(), enrollments, "{case}");
        }
    }
    Ok(())
}

#[test]
fn test_start_account_again_with_no_loss_given_starts_only_on_a_signed_one() {
    run(Backend::Scripted, only_on_a_signed_loss);
    run(Backend::Service, only_on_a_signed_loss);
}

/// The version of `identity.json` the Dispatch holds, with a signature the identity key didn't
/// make.
async fn signed_by_another(world: &World, id: &TestIdentity) -> TestResult<SignedDoc> {
    let held = at_dispatch(world, id).await?;
    let body = held.signed().body_bytes()?;
    let another = SignedDoc::from_parts(&body, &[7; 64]);
    assert!(IdentityDoc::verify(&another, &id.public()).is_err());
    Ok(another)
}

/// The Dispatch went back to an earlier version of the account and gives no notice, while the
/// Homeserver shows the version it had taken since. With no wallet to tell that loss, as on a
/// new phone, the Dispatch's own answer tells it: whoever holds the identity key goes on, also
/// where that earlier version names the installation it took over from. With neither file left,
/// only the records of the device that signs tell it.
async fn where_the_dispatch_went_back(world: &World) -> TestResult {
    let names = [
        "new phone",
        "no backup",
        "the device that signs",
        "the device that signs, another body",
        "only the device that signs",
        "the device that took over",
    ];
    for (case, id) in names.into_iter().zip(identities(world, names).await?) {
        let (mut own, wallet, mut saved) = joined(world, &id).await?;
        wallet.shutdown().await?;
        if case == "the device that took over" {
            Installation::new(world, &id)?.take_over().await?;
        }
        let before = at_dispatch(world, &id).await?.signed().clone();
        if case == "the device that took over" {
            saved = own.take_over().await?;
        }
        own.with_signer(async |signer| Ok(signer.set_record_max_age(Some(86_400)).await?))
            .await?;
        started(world, &id, FIRST, &saved).await?;
        let before = match case {
            "the device that signs, another body" => another_body(world, &id).await?,
            _ => before,
        };
        if case == "no backup" {
            world.files().remove(id.public(), SIGNER_BACKUP_PATH);
        }
        let mut phone = Installation::new(world, &id)?;
        let (here, saved) = match case {
            "new phone" | "no backup" => (&mut phone, None),
            _ => (&mut own, Some(saved)),
        };
        here.through(|inner| Answers {
            inner,
            key: its_key(),
            says: went_back(before),
        });
        if case == "only the device that signs" {
            for path in [IDENTITY_PATH, SIGNER_BACKUP_PATH] {
                world.files().remove(id.public(), path);
            }
            for _ in 0..2 {
                let stopped = here.restore(saved.as_deref().ok_or("the saved ID")?).await;
                assert_eq!(code(&stopped).as_deref(), Some("stopped"), "{stopped:?}");
            }
        }
        // With nothing on the Homeserver above it, the Dispatch's answer alone tells no loss.
        let first = match case {
            "the device that signs, another body" | "only the device that signs" => {
                let shown = here.survey(saved.as_deref()).await?;
                assert_eq!(shown.loss.generation, FIRST, "{case}");
                let stopped = here.start(saved.as_deref(), ORIGIN, None).await;
                assert_eq!(code(&stopped).as_deref(), Some("stopped"), "{case}");
                here.start(saved.as_deref(), ORIGIN, Some(shown.loss)).await
            }
            _ => here.start(saved.as_deref(), ORIGIN, None).await,
        };
        let first = first.map_err(|error| format!("{case}: {error:?}"))?;
        // Another copy of this device's records may have signed the other body: its ID is theirs.
        let kept = case != "the device that signs, another body";
        assert!(saved.is_none_or(|saved| (saved == first.signer_id) == kept));
        started(world, &id, 2, &first.signer_id).await?;
    }
    Ok(())
}

#[test]
fn test_start_account_again_where_the_dispatch_went_back() {
    run(Backend::Scripted, where_the_dispatch_went_back);
    run(Backend::Service, where_the_dispatch_went_back);
}

/// The Dispatch as it refuses each version delivered to it, for good.
fn refuses_each_version(inner: Arc<dyn Transport>) -> impl Transport {
    Answers {
        inner,
        key: its_key(),
        says: |request: &Request| {
            (request.method == "PUT").then(|| (400, refusal("bad_request", json!({}))))
        },
    }
}

/// The Homeserver shows what the Dispatch never took: the backup of a device whose versions it
/// refused, beside the `identity.json` of the phone that signs now, or another body of the version
/// it serves. That is no loss, and nothing starts by itself. The account set up again signs here,
/// on that device and on a new phone, over whatever those files show. With the ID the wallet
/// saved, the phone that signs keeps the role, and nothing changes.
async fn over_files_the_dispatch_never_took(world: &World) -> TestResult {
    let names = [
        "refused",
        "refused, saved",
        "refused, new phone",
        "another body, new phone",
    ];
    for (case, id) in names.into_iter().zip(identities(world, names).await?) {
        let (mut own, wallet, saved) = joined(world, &id).await?;
        wallet.shutdown().await?;
        let signs = Installation::new(world, &id)?;
        if case == "another body, new phone" {
            signs.take_over().await?;
            publish_another(world, &id).await?;
        } else {
            let [_, before] = published(world, &id).await?;
            let direct = own.host.clone();
            own.through(refuses_each_version);
            for number in [2, 3] {
                assert!(own.approve(&own.ask(number).await?).await.is_err());
            }
            own.host = direct;
            let [_, refused] = published(world, &id).await?;
            publish(world, &id, SIGNER_BACKUP_PATH, &before.ok_or("none")?).await?;
            signs.take_over().await?;
            let refused = refused.ok_or("none")?;
            let shown = serde_json::from_slice::<SignerBackup>(&refused)?.open(id.key())?;
            let held = at_dispatch(world, &id).await?;
            assert!(shown.identity_doc().version() > held.version(), "{case}");
            publish(world, &id, SIGNER_BACKUP_PATH, &refused).await?;
        }
        let here = match case {
            "refused" | "refused, saved" => own,
            _ => Installation::new(world, &id)?,
        };
        let saved = (case == "refused, saved").then_some(saved);
        let (held, files) = (at_dispatch(world, &id).await?, published(world, &id).await?);
        if case == "refused, saved" {
            let first = here.start(saved.as_deref(), ORIGIN, None).await;
            assert!(matches!(first, Err(WalletError::NotSigner)), "{first:?}");
            let shown = here.survey(saved.as_deref()).await;
            assert!(matches!(shown, Err(WalletError::NotSigner)), "{shown:?}");
            assert_eq!(at_dispatch(world, &id).await?.hash(), held.hash());
            assert!(published(world, &id).await? == files);
            continue;
        }
        let first = here.set_up_again(None).await;
        let first = first.map_err(|error| format!("{case}: {error:?}"))?;
        started(world, &id, 2, &first.signer_id).await?;
        here.approve(&here.ask(4).await?).await?;
        assert!(matches!(
            signs.start(Some(&held.body().signer), ORIGIN, None).await,
            Err(WalletError::NotSigner)
        ));
    }
    Ok(())
}

#[test]
fn test_start_account_again_signs_over_files_the_dispatch_never_took() {
    run(Backend::Scripted, over_files_the_dispatch_never_took);
    run(Backend::Service, over_files_the_dispatch_never_took);
}

/// The Dispatch shows an `identity.json` that the identity key didn't sign, or answers a delivery
/// with one. That is no loss, so with none given nothing starts, and the same call goes on later.
async fn on_a_copy_no_one_signed(world: &World) -> TestResult {
    let names = ["the device that signs", "new phone", "delivery"];
    for (case, id) in names.into_iter().zip(identities(world, names).await?) {
        let (own, wallet, saved) = joined(world, &id).await?;
        wallet.shutdown().await?;
        let (mut here, saved) = match case {
            "the device that signs" => (own, Some(saved)),
            _ => (Installation::new(world, &id)?, None),
        };
        let direct = here.host.clone();
        let shows = went_back(signed_by_another(world, &id).await?);
        here.through(|inner| Answers {
            inner,
            key: its_key(),
            says: move |request: &Request| {
                let shown = case != "delivery" || request.method == "PUT";
                shown.then(|| shows(request)).flatten()
            },
        });
        let (held, enrollments) = (at_dispatch(world, &id).await?, world.enrollments_sent());
        let answer = here.start(saved.as_deref(), ORIGIN, None).await;
        assert_eq!(world.enrollments_sent(), enrollments, "{case}: {answer:?}");
        let again = matches!(answer, Err(WalletError::RetryLater { .. }));
        assert!(again, "{case}: {answer:?}");
        assert_eq!(at_dispatch(world, &id).await?.hash(), held.hash(), "{case}");
        here.host = direct;
        let here = here.start(saved.as_deref(), ORIGIN, None).await?;
        started(world, &id, FIRST, &here.signer_id).await?;
    }
    Ok(())
}

#[test]
fn test_start_account_again_never_on_a_copy_no_one_signed() {
    run(Backend::Scripted, on_a_copy_no_one_signed);
    run(Backend::Service, on_a_copy_no_one_signed);
}

/// The Dispatch shows such a copy for good. That locks no one out: a loss the wallet tells, or a
/// start that has begun, goes on past it.
async fn past_a_copy_no_one_signed(world: &World) -> TestResult {
    let names = ["told", "begun", "begun, told"];
    for (case, id) in names.into_iter().zip(identities(world, names).await?) {
        let (mut own, wallet, saved) = joined(world, &id).await?;
        wallet.shutdown().await?;
        let unsigned = signed_by_another(world, &id).await?;
        lose(world, &id, true).await?;
        if case != "told" {
            world.unreachable("PUT", "/identity");
            assert!(own.start_again(&saved, FIRST).await.is_err(), "{case}");
            assert_eq!(world.faults_left(), 0, "{case}");
        }
        own.through(|inner| Answers {
            inner,
            key: its_key(),
            says: went_back(unsigned),
        });
        let told = case.ends_with("told").then(|| loss(FIRST));
        let first = own.start(Some(&saved), ORIGIN, told).await;
        let first = first.map_err(|error| format!("{case}: {error:?}"))?;
        let given = if case == "told" { 2 } else { 3 };
        started(world, &id, given, &first.signer_id).await?;
    }
    Ok(())
}

#[test]
fn test_start_account_again_past_a_copy_no_one_signed() {
    run(Backend::Scripted, past_a_copy_no_one_signed);
    run(Backend::Service, past_a_copy_no_one_signed);
}

/// The Dispatch lost the account and its mark, so it gives no notice: the wallet's calls answer
/// `dispatch_not_found`, and nothing tells a loss. The tap in the settings starts the account
/// again on the device that signs, with the ID the wallet saved.
async fn where_nothing_tells_the_loss(world: &World) -> TestResult {
    let [id] = identities(world, ["untold"]).await?;
    let (own, wallet, saved) = joined(world, &id).await?;
    lose_all_but(world, &id, Left::Nothing).await?;
    let read = wallet.receive().await;
    assert_eq!(code(&read).as_deref(), Some("dispatch_not_found"));
    assert_eq!(wallet.account_loss().await?, None);

    let first = own.start(Some(&saved), ORIGIN, None).await?;
    assert_eq!(first.signer_id, saved);
    started(world, &id, 2, &saved).await?;
    goes_on(world, &wallet, 2).await?;
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_start_account_again_where_nothing_tells_the_loss() {
    run(Backend::Scripted, where_nothing_tells_the_loss);
    run(Backend::Service, where_nothing_tells_the_loss);
}

/// The host's address is another Dispatch, which never held the account and says so. The one
/// the identity is at decides: named by `identity.json`, by the signer's backup or by this
/// device's records.
async fn at_the_identitys_own_dispatch(world: &World) -> TestResult {
    let names = ["both", "backup", "records"];
    let ids = identities(world, names).await?;
    let all: Vec<_> = ids.iter().collect();
    world.add_dispatch(ANOTHER, &all).await?;
    for (case, id) in names.into_iter().zip(&ids) {
        let (own, wallet, _) = joined(world, id).await?;
        if case != "both" {
            world.files().remove(id.public(), IDENTITY_PATH);
        }
        if case == "records" {
            world.files().remove(id.public(), SIGNER_BACKUP_PATH);
        }
        let phone = Installation::new(world, id)?;
        let here = if case == "records" { &own } else { &phone };
        // Its own Dispatch serves the account, so nothing starts again.
        let served = here.start(None, ANOTHER, None).await?;
        let held = at_dispatch(world, id).await?;
        assert_eq!(held.generation(), FIRST, "{case}");
        assert_eq!(held.body().signer, *served.signer_id, "{case}");
        if case == "records" {
            assert!(world.files().identity_doc(&id.public()).is_none());
            world.files().remove(id.public(), SIGNER_BACKUP_PATH);
        }
        lose_all_but(world, id, Left::Nothing).await?;
        let first = here.start(None, ANOTHER, None).await?;
        started(world, id, 2, &first.signer_id).await?;
        goes_on(world, &wallet, 2).await?;
        wallet.shutdown().await?;
    }
    Ok(())
}

#[test]
fn test_start_account_again_at_the_identitys_own_dispatch() {
    run(Backend::Scripted, at_the_identitys_own_dispatch);
    run(Backend::Service, at_the_identitys_own_dispatch);
}

/// The account went on at another Dispatch, and the Homeserver still shows the files from
/// before, which name the first one. That one says truthfully that it holds no account. This
/// device's newer records name the one that serves it, also where they are damaged in part: it is
/// the one asked, and the one the account starts again at once it is lost there too.
async fn at_the_dispatch_the_newest_copy_names(world: &World) -> TestResult {
    let names = ["asked", "told", "damaged"];
    let ids = identities(world, names).await?;
    world
        .add_dispatch(ANOTHER, &ids.iter().collect::<Vec<_>>())
        .await?;
    for (case, id) in names.into_iter().zip(&ids) {
        let (own, wallet, saved) = joined(world, id).await?;
        wallet.shutdown().await?;
        let [identity, backup] = published(world, id).await?;
        let (identity, backup) = (identity.ok_or("no copy")?, backup.ok_or("no copy")?);
        let shows_the_old_files = async || {
            publish(world, id, IDENTITY_PATH, &identity).await?;
            publish(world, id, SIGNER_BACKUP_PATH, &backup).await
        };
        lose_all_but(world, id, Left::Nothing).await?;
        own.with_signer(async |signer| {
            let confirmed = UserConfirmed::shown_and_confirmed();
            signer.declare_provider_loss(ANOTHER, confirmed).await?;
            Ok(())
        })
        .await?;
        shows_the_old_files().await?;
        if case == "damaged" {
            own.damage_flow()?;
        }
        let told = (case == "told").then(|| loss(FIRST));
        let here = own.start(Some(&saved), ORIGIN, told.clone()).await;
        let here = here.map_err(|error| format!("{case}: {error:?}"))?;
        let held = held_at(world, ANOTHER, id).await?;
        assert_eq!(held.generation(), 2, "{case}");
        assert_eq!(held.body().signer, *here.signer_id, "{case}");
        assert!(at_dispatch(world, id).await.is_err(), "{case}");

        shows_the_old_files().await?;
        world.advance_ms(1_000);
        Box::pin(world.lose_account(ANOTHER, id)).await?;
        Box::pin(world.retire(ANOTHER, id, 2)).await?;
        let first = own.start(Some(&here.signer_id), ORIGIN, told).await;
        let first = first.map_err(|error| format!("{case}: {error:?}"))?;
        let held = held_at(world, ANOTHER, id).await?;
        assert_eq!(held.generation(), 3, "{case}");
        assert_eq!(held.body().signer, *first.signer_id, "{case}");
        assert!(at_dispatch(world, id).await.is_err(), "{case}");
        let shown = world.files().identity_doc(&id.public());
        assert_eq!(shown.map(|doc| doc.hash()), Some(held.hash()), "{case}");
    }
    Ok(())
}

#[test]
fn test_start_account_again_at_the_dispatch_the_newest_copy_names() {
    run(Backend::Scripted, at_the_dispatch_the_newest_copy_names);
    run(Backend::Service, at_the_dispatch_the_newest_copy_names);
}

/// The start that has begun went to another Dispatch than every copy of `identity.json` names,
/// and only this device's records tell. It can't be finished, and the next one goes there too.
async fn where_the_first_start_went(world: &World) -> TestResult {
    let [id] = identities(world, ["moved"]).await?;
    world.add_dispatch(ANOTHER, &[&id]).await?;
    let (own, wallet, saved) = joined(world, &id).await?;
    wallet.shutdown().await?;
    lose_all_but(world, &id, Left::Nothing).await?;
    world.unreachable("POST", "/enroll");
    own.with_signer(async |signer| {
        let confirmed = UserConfirmed::shown_and_confirmed();
        let stopped = signer.declare_provider_loss(ANOTHER, confirmed).await;
        assert!(stopped.is_err());
        Ok(())
    })
    .await?;
    world.refuse("PUT", "/identity", 404, "refused");
    world.refuse("PUT", "/identity", 404, "refused");
    let first = own.start(Some(&saved), ORIGIN, None).await?;
    assert_eq!(world.faults_left(), 0);
    let held = held_at(world, ANOTHER, &id).await?;
    assert_eq!(held.generation(), 3);
    assert_eq!(held.body().signer, *first.signer_id);
    assert!(at_dispatch(world, &id).await.is_err());
    Ok(())
}

#[test]
fn test_start_account_again_where_the_first_start_went() {
    run(Backend::Scripted, where_the_first_start_went);
    run(Backend::Service, where_the_first_start_went);
}

/// The Dispatch lost all it knew of the account, and then the one a start had enrolled, whose
/// mark records no version yet. It answers that it doesn't host the identity, while its
/// discovery still names that enrollment. The account starts again there, on the device whose
/// start stopped and on another one, with a loss given and with none.
async fn past_a_mark_left_without_its_account(world: &World) -> TestResult {
    let names = ["here", "here, told", "elsewhere", "elsewhere, told"];
    for (case, id) in names.into_iter().zip(identities(world, names).await?) {
        let (own, wallet, saved) = joined(world, &id).await?;
        lose_all_but(world, &id, Left::Nothing).await?;
        world.unreachable("PUT", "/identity");
        let stopped = own.start(Some(&saved), ORIGIN, None).await;
        assert!(
            stopped.is_err() && world.faults_left() == 0,
            "{case}: {stopped:?}"
        );
        lose(world, &id, false).await?;
        let read = wallet.receive().await;
        assert_eq!(code(&read).as_deref(), Some("dispatch_not_found"), "{case}");

        let here = if case.starts_with("else") {
            Installation::new(world, &id)?
        } else {
            own
        };
        let told = case.ends_with("told").then(|| loss(FIRST));
        let first = here.start(Some(&saved), ORIGIN, told).await;
        let first = first.map_err(|error| format!("{case}: {error:?}"))?;
        let given = at_dispatch(world, &id).await?.generation();
        assert!(given > FIRST, "{case}");
        started(world, &id, given, &first.signer_id).await?;
        goes_on(world, &wallet, given).await?;
        wallet.shutdown().await?;
    }
    Ok(())
}

#[test]
fn test_start_account_again_past_a_mark_left_without_its_account() {
    run(Backend::Scripted, past_a_mark_left_without_its_account);
    run(Backend::Service, past_a_mark_left_without_its_account);
}

/// The user closes the account on the device that signs while another one asks about it. That
/// call signs nothing, and says to try again. The next one finds that the Dispatch holds nothing
/// of the account the signer's backup names, and starts it again.
async fn while_the_account_is_closed(world: &World) -> TestResult {
    let [id] = identities(world, ["closed"]).await?;
    let (own, wallet, saved) = joined(world, &id).await?;
    wallet.shutdown().await?;
    let mut phone = Installation::new(world, &id)?;
    let (reached, go) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let asked = AtomicU32::new(0);
    phone.through(|inner| Waits {
        inner,
        // The survey reads the apps too, and before that question.
        held: move |request: &Request| {
            request.path_and_query.ends_with("/apps") && asked.fetch_add(1, Ordering::SeqCst) == 1
        },
        reached: reached.clone(),
        go: go.clone(),
    });
    let enrollments = world.enrollments_sent();
    let close = async {
        reached.notified().await;
        let closed = own
            .with_signer(async |signer| {
                let confirmed = UserConfirmed::shown_and_confirmed();
                Ok(signer.close_account(confirmed).await?)
            })
            .await;
        // The next account is a later one than the one closed (Dispatch account binding 1).
        world.advance_ms(1_000);
        go.notify_one();
        closed
    };
    let start = async || phone.start(Some(&saved), ORIGIN, None).await;
    let (refused, closed) = tokio::join!(start(), close);
    closed?;
    let again = matches!(refused, Err(WalletError::RetryLater { .. }));
    assert!(again, "{refused:?}");
    assert_eq!(world.enrollments_sent(), enrollments);
    let first = start().await?;
    started(world, &id, 2, &first.signer_id).await
}

#[test]
fn test_start_account_again_while_the_account_is_closed() {
    run(Backend::Scripted, while_the_account_is_closed);
    run(Backend::Service, while_the_account_is_closed);
}

/// No copy of `identity.json` is left, and the Dispatch doesn't host the identity, as for one
/// that never had an account: nothing starts, and the ordinary set-up gives it one.
async fn with_no_copy_and_no_account(world: &World) -> TestResult {
    let [id] = identities(world, ["nothing"]).await?;
    let (_own, wallet, _) = joined(world, &id).await?;
    wallet.shutdown().await?;
    world.files().remove(id.public(), IDENTITY_PATH);
    world.files().remove(id.public(), SIGNER_BACKUP_PATH);
    lose_all_but(world, &id, Left::Nothing).await?;
    let phone = Installation::new(world, &id)?;
    let enrollments = world.enrollments_sent();
    let refused = phone.sign_again().await;
    assert_eq!(code(&refused).as_deref(), Some("stopped"), "{refused:?}");
    assert_eq!(world.enrollments_sent(), enrollments);
    let wallet = phone.join(phone.ask(2).await?).await?;
    assert_eq!(at_dispatch(world, &id).await?.generation(), FIRST);
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_start_account_again_leaves_an_unknown_identity_to_its_set_up() {
    run(Backend::Scripted, with_no_copy_and_no_account);
    run(Backend::Service, with_no_copy_and_no_account);
}

/// Stop `wallet` as a feed that contradicts its records does.
async fn raise_alarm(wallet: &NativeWallet) -> TestResult {
    wallet
        .with_wallet(|app| {
            Box::pin(async move {
                app.app_mut().raise_rollback("paykit", "test").await?;
                Ok(())
            })
        })
        .await?;
    Ok(())
}

/// No loss while the Dispatch serves the account, in an outage, or on a notice whose data the
/// operator may still bring back.
async fn no_loss_on_a_passing_failure(world: &World) -> TestResult {
    let [id] = identities(world, ["passing"]).await?;
    let (_own, wallet, _) = joined(world, &id).await?;
    assert_eq!(wallet.account_loss().await?, None);
    Box::pin(world.set_account_missing(ORIGIN, &id, true)).await?;
    assert!(wallet.receive().await?.stopped);
    let told = wallet.recovery_required().await?.ok_or("no notice")?;
    assert!(!told.permanent);
    assert_eq!(wallet.account_loss().await?, None);
    Box::pin(world.set_account_missing(ORIGIN, &id, false)).await?;
    wallet.receive().await?;
    world.lose_dispatch(ORIGIN);
    for _ in 0..4 {
        assert!(wallet.receive().await.is_err());
        world.advance_ms(3_600_000);
    }
    assert_eq!(wallet.account_loss().await?, None);
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_account_loss_is_none_on_a_failure_that_can_pass() {
    run(Backend::Scripted, no_loss_on_a_passing_failure);
    run(Backend::Service, no_loss_on_a_passing_failure);
}

/// The operator said that the data stays lost: the wallet answers it, also reopened, until it
/// followed the new start.
async fn data_lost(world: &World) -> TestResult {
    let [id] = identities(world, ["lost"]).await?;
    let (own, wallet, saved) = joined(world, &id).await?;
    lose(world, &id, true).await?;
    assert!(wallet.receive().await?.stopped);
    assert_eq!(wallet.account_loss().await?, Some(loss(FIRST)));
    let app = wallet.app_id().await?;
    wallet.shutdown().await?;
    let wallet = own.host.load(app).await?;
    assert_eq!(wallet.account_loss().await?, Some(loss(FIRST)));
    own.start_again(&saved, FIRST).await?;
    wallet.receive().await?;
    assert_eq!(wallet.account_loss().await?, None);
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_account_loss_names_data_that_stays_lost() {
    run(Backend::Scripted, data_lost);
    run(Backend::Service, data_lost);
}

/// The wallet stopped over data that contradicts its own.
async fn data_contradicts(world: &World) -> TestResult {
    let [id] = identities(world, ["contradicts"]).await?;
    let (own, wallet, saved) = joined(world, &id).await?;
    raise_alarm(&wallet).await?;
    let told = AccountLoss {
        reason: AccountLossReason::DataContradicts,
        ..loss(FIRST)
    };
    assert_eq!(wallet.account_loss().await?, Some(told));
    own.start_again(&saved, FIRST).await?;
    wallet.receive().await?;
    assert_eq!(wallet.account_loss().await?, None);
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_account_loss_names_data_that_contradicts() {
    run(Backend::Scripted, data_contradicts);
    run(Backend::Service, data_contradicts);
}

/// A copy on another device took over: this one offers nothing, whatever stopped it.
async fn none_while_paused(world: &World) -> TestResult {
    let [id] = identities(world, ["paused"]).await?;
    let (_own, wallet, _) = joined(world, &id).await?;
    let phone = Installation::new(world, &id)?;
    let copy = phone
        .host
        .restore(wallet.app_id().await?, wallet.backup().await?)
        .await?;
    copy.receive().await?;
    for _ in 0..4 {
        if wallet.paused().await?.is_some() {
            break;
        }
        let _ = wallet.receive().await;
    }
    assert!(wallet.paused().await?.is_some());
    raise_alarm(&wallet).await?;
    assert!(wallet.restore_state().await?.alarm.is_some());
    assert_eq!(wallet.account_loss().await?, None);
    copy.shutdown().await?;
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_account_loss_is_none_while_another_copy_took_over() {
    run(Backend::Scripted, none_while_paused);
    run(Backend::Service, none_while_paused);
}

/// The shop asks the wallet's identity for a payment, and the wallet reads the request.
async fn asked_by(
    shop: &mut Paykit,
    id: &TestIdentity,
    wallet: &NativeWallet,
    reference: &str,
) -> TestResult<RequestId> {
    let draft = RequestDraft::new(
        PaymentAmount {
            asset: Asset::new("btc")?,
            value: Decimal::new("1")?,
        },
        PaymentReference::new(reference)?,
        RequestDestination::Endpoints(BTreeMap::from([(
            PaymentEndpointIdentifier::new("btc-lightning-bolt11")?,
            PaymentEndpointPayload::new(&format!("lnbc1{reference}"))?,
        )])),
    );
    let sent = Box::pin(shop.send_request(id.public(), draft)).await?;
    let generation = wallet.receive().await?.generation;
    reconcile::receive(wallet, generation).await?;
    Ok(sent.request.ok_or("missing request")?.into())
}

/// The refusal of a payment, or none when it was paid.
async fn pay(
    wallet: &NativeWallet,
    request: &RequestId,
    confirmed: Vec<Arc<PaymentRefusal>>,
) -> TestResult<Option<WalletError>> {
    let options = PaymentOptions {
        confirmed_refusals: confirmed,
        ..Default::default()
    };
    match Box::pin(wallet.pay_request(request.clone(), options))
        .await?
        .decision
    {
        PaymentDecision::Outcome {
            outcome: PaymentOutcome::Paid { .. },
        } => Ok(None),
        PaymentDecision::Outcome { .. } => Err("neither paid nor refused".into()),
        PaymentDecision::Error { error } => Ok(Some(error)),
    }
}

/// The whole way: the Dispatch loses its data, the wallet stops and answers the loss, the user
/// taps, and the wallet goes on. A new request is paid as ever, and one from before the loss
/// only by hand, after the user saw that it may already be paid (Paykit spec 7.3).
async fn from_the_loss_to_the_next_payment(world: &World) -> TestResult {
    let [id] = identities(world, ["buyer"]).await?;
    let (own, wallet, saved) = joined(world, &id).await?;
    let account = Account::open(own.root.path(), world.clock().clone());
    let mut shop = Box::pin(reconcile::shop(world, &wallet)).await?;
    let old = asked_by(&mut shop, &id, &wallet, "old").await?;

    world.advance_ms(11 * 60_000);
    lose(world, &id, true).await?;
    assert!(wallet.receive().await?.stopped);
    let refused = pay(&wallet, &old, Vec::new()).await?;
    assert!(
        matches!(&refused, Some(WalletError::Recovery { failure })
            if failure.code == "recovery_required"),
        "{refused:?}"
    );
    let told = wallet.account_loss().await?.ok_or("no loss answered")?;

    let secret = id.key().secret_bytes().into();
    let again = own
        .host
        .start_account_again(secret, Some(saved), ORIGIN.into(), Some(told));
    again.await?;
    reconcile::receive(&wallet, 2).await?;
    reconcile::finish(&wallet).await?;
    assert_eq!(wallet.account_loss().await?, None);

    world.advance_ms(11 * 60_000);
    while Box::pin(shop.receive(None)).await?.report.more {}
    // Until 40 minutes after the start, another app may still have paid a request at the lost
    // account.
    let soon = asked_by(&mut shop, &id, &wallet, "soon").await?;
    let warned = pay(&wallet, &soon, Vec::new()).await?;
    let code = warned.as_ref().and_then(WalletError::failure);
    assert_eq!(code.ok_or("paid with no warning")?.code(), "may_be_paid");
    world.advance_ms(40 * 60_000);
    while Box::pin(shop.receive(None)).await?.report.more {}
    let new = asked_by(&mut shop, &id, &wallet, "new").await?;
    let refused = pay(&wallet, &new, Vec::new()).await?;
    assert!(refused.is_none(), "{refused:?}");
    assert_eq!(account.count(), 1);

    let warned = pay(&wallet, &old, Vec::new())
        .await?
        .ok_or("paid with no warning")?;
    let failure = warned.failure().ok_or("no failure")?;
    assert_eq!(failure.code(), "may_be_paid");
    let refusal = failure.refusal().ok_or("nothing to confirm")?;
    let RefusalKind::MayBePaid { doubt: Some(doubt) } = refusal.kind() else {
        return Err("another refusal".into());
    };
    let before = doubt.before_loss.ok_or("no loss in the warning")?;
    assert_eq!(before.generation, 2);
    assert_eq!(account.count(), 1);
    assert!(pay(&wallet, &old, vec![refusal]).await?.is_none());
    assert_eq!(account.count(), 2);
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_account_starts_again_and_an_earlier_request_is_paid_by_hand_only() {
    run(Backend::Scripted, from_the_loss_to_the_next_payment);
    run(Backend::Service, from_the_loss_to_the_next_payment);
}
