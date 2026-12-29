//! A host `pay` that answers after the wallet stopped waiting, while the wallet can't record
//! what it says: the answer stays until its proof is in the journal (Paykit spec 7.2).

use super::{
    method::Account,
    reconcile::{finish, receive, reconcile, shop},
    storage::DeviceStore,
    wallet::{enrolled_payer, host, run},
};
use crate::{
    flights::{AppId, Waited},
    wallet::{journaled, settle},
    ConfirmedResolution, MethodError, MethodOutcome, NativeWallet, PaymentDecision, PaymentOptions,
    PaymentOutcome, PaymentStage, RuntimeTimer, WalletError,
};
use paykit_lib::{
    Asset, AttemptId, Decimal, PaymentAmount, PaymentEndpointIdentifier, PaymentEndpointPayload,
    PaymentReference,
};
use paykit_sdk::{
    AppScopes, PayOptions, PayeeStatus, Paykit, RequestDestination, RequestDraft, RequestRef,
    Resolution, Stage,
};
use pubky_dispatch_client::{
    app::UserConfirmed,
    error::TransportError,
    store::MemoryStore,
    testing::{issue_cert, AppSpec, ProtocolSpec, Router, TestSigner},
    transport::{BoxFuture, Request, Response, Transport},
};
use pubky_dispatch_core::{
    ops::{KeyBundlePut, OpKind},
    records::{seal_bundle_parts, RenewedCert, DAY_MS},
};
use pubky_dispatch_harness::{Backend, World};
use pubky_dispatch_signer::{CertChange, Signer};
use std::{
    collections::BTreeMap,
    error::Error,
    sync::{atomic::Ordering, Arc, Mutex},
    time::Duration,
};
use tokio::sync::oneshot;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

mod reads;

pub(super) fn draft() -> TestResult<RequestDraft> {
    let amount = PaymentAmount {
        asset: Asset::new("btc")?,
        value: Decimal::new("1")?,
    };
    let endpoints = BTreeMap::from([(
        PaymentEndpointIdentifier::new("btc-lightning-bolt11")?,
        PaymentEndpointPayload::new("lnbc1latepaid")?,
    )]);
    Ok(RequestDraft::new(
        amount,
        PaymentReference::new("late-paid")?,
        RequestDestination::Endpoints(endpoints),
    ))
}

/// The request of `draft` the shop sent to the buyer, held by `wallet`.
async fn requested(
    world: &World,
    wallet: &NativeWallet,
    draft: RequestDraft,
) -> TestResult<RequestRef> {
    Ok(Box::pin(requested_by_shop(world, wallet, draft)).await?.1)
}

/// [`requested`], with the shop that sent it.
pub(super) async fn requested_by_shop(
    world: &World,
    wallet: &NativeWallet,
    draft: RequestDraft,
) -> TestResult<(Paykit, RequestRef)> {
    receive(wallet, 0).await?;
    let mut shop = Box::pin(shop(world, wallet)).await?;
    let request = Box::pin(shop.send_request(world.identity("buyer")?.public(), draft))
        .await?
        .request
        .ok_or("missing request")?;
    receive(wallet, 0).await?;
    Ok((shop, request))
}

/// Pay `request` with a `pay` the account holds past the wallet's wait. Returns the attempt,
/// its `pay` still running and counted as in flight.
async fn pay_held(wallet: &NativeWallet, request: &RequestRef) -> TestResult<String> {
    let options = PaymentOptions::default();
    let paying = Box::pin(wallet.pay_request((*request).into(), options)).await?;
    let PaymentDecision::Outcome {
        outcome: PaymentOutcome::Pending { attempt_id },
    } = paying.decision
    else {
        return Err("expected the payment pending past the wallet's wait".into());
    };
    wallet.rail().flights().set_in_flight(&attempt_id, true);
    Ok(attempt_id)
}

/// The held `pay` answers now, paid.
async fn answer(account: &Account, attempt: &str) -> TestResult {
    account.park.store(false, Ordering::SeqCst);
    account.finish.notify_one();
    for _ in 0..1000 {
        if !account.flights.standing(attempt).running {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    Err("the held payment never answered".into())
}

/// Settle `wallet`'s late answers now, as its worker does. Whether it is done, with no resume to
/// try again.
async fn settled(wallet: &NativeWallet, app: &AppId) -> TestResult<bool> {
    let flights = wallet.rail().flights().clone();
    Ok(wallet
        .lend(async |sdk| settle(sdk, &flights, app).await)
        .await?)
}

/// The answer kept for `attempt` says it was paid.
fn keeps_paid(account: &Account, attempt: &str) -> bool {
    matches!(
        account.flights.late(attempt),
        Some(Ok(MethodOutcome::Paid { .. }))
    )
}

/// The proofs of `attempt` the wallet reports as sent, one for each paid outcome.
pub(super) async fn proofs(wallet: &NativeWallet, attempt: &str) -> TestResult<Vec<String>> {
    let outcomes = wallet.payment_outcomes().await?;
    Ok(outcomes
        .into_iter()
        .filter_map(|outcome| match outcome {
            PaymentOutcome::Paid {
                attempt_id,
                proof_message_id: Some(proof),
            } if attempt_id == attempt => Some(proof),
            _ => None,
        })
        .collect())
}

/// The kept answer is recorded with its proof and let go. Settling and resuming again sends
/// no second proof, and nothing was paid twice.
async fn recorded_once(
    wallet: &NativeWallet,
    app: &AppId,
    account: &Account,
    attempt: &str,
) -> TestResult {
    assert!(settled(wallet, app).await?);
    assert!(account.flights.late(attempt).is_none());
    let sent = proofs(wallet, attempt).await?;
    assert_eq!(sent.len(), 1);
    let entries = wallet.payments().await?;
    let [entry] = entries.as_slice() else {
        return Err("expected one payment".into());
    };
    assert_eq!(entry.attempt_id, attempt);
    assert!(entry.paid_by_method && matches!(entry.stage, PaymentStage::Finished));
    assert!(settled(wallet, app).await?);
    Box::pin(wallet.resume_payments()).await?;
    assert_eq!(proofs(wallet, attempt).await?, sent);
    assert_eq!(account.calls.load(Ordering::SeqCst), 1);
    assert_eq!(account.count(), 1);
    Ok(())
}

/// Renew the wallet's certificate with `scopes`, and receive until it runs with it and holds
/// its scope keys.
async fn renewed(
    world: &World,
    signer: &mut Signer,
    wallet: &NativeWallet,
    app: AppId,
    scopes: AppScopes,
) -> TestResult {
    let scopes = scopes.build()?.scopes;
    let change = CertChange {
        scopes: Some(scopes.clone()),
        ..Default::default()
    };
    // Each renewal is issued after the one before.
    world.advance_ms(1_000);
    Box::pin(signer.renew(app, change)).await?;
    for _ in 0..4 {
        receive(wallet, 0).await?;
        let ready = wallet
            .lend(async |sdk| {
                let sdk = sdk.app();
                let held = |scope: &String| sdk.scope_key(sdk.data_epoch(), scope).is_some();
                sdk.cert().scopes() == scopes.as_slice() && scopes.iter().all(held)
            })
            .await?;
        if ready {
            return Ok(());
        }
    }
    Err("the wallet does not run with its renewed certificate".into())
}

/// The user marks a payment failed while its `pay` runs, and the wallet's certificate is
/// renewed without `paykit_pay`. The `pay` then answers that it was paid, while the wallet
/// can't look at finished payments again: the answer stays, and is recorded with its proof
/// once the wallet has `paykit_pay` back (Paykit spec 7.2, "What a payment method declares").
async fn late_paid_without_the_pay_scope(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open_held(root.path(), world.clock().clone()));
    // Only the late answer says the payment was made.
    account.lookup_silent.store(true, Ordering::SeqCst);
    let (_host, wallet, id, mut signer) =
        Box::pin(enrolled_payer(world, root.path(), account.clone())).await?;
    let app: AppId = crate::fixed(id, "app id")?;
    let request = Box::pin(requested(world, &wallet, draft()?)).await?;
    let attempt = Box::pin(pay_held(&wallet, &request)).await?;
    world.advance_ms(DAY_MS);
    wallet
        .lend(async |sdk| Box::pin(marked_failed(sdk, &attempt)).await)
        .await??;
    let contacts = AppScopes::new().contacts();
    Box::pin(renewed(world, &mut signer, &wallet, app, contacts)).await?;

    answer(&account, &attempt).await?;
    assert!(!settled(&wallet, &app).await?);
    assert!(
        keeps_paid(&account, &attempt),
        "the late answer was dropped"
    );
    assert!(proofs(&wallet, &attempt).await?.is_empty());

    let pay = AppScopes::new().pay();
    Box::pin(renewed(world, &mut signer, &wallet, app, pay)).await?;
    recorded_once(&wallet, &app, &account, &attempt).await?;
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_late_answer_paid_without_the_pay_scope_stays_until_recorded() {
    run(Backend::Scripted, late_paid_without_the_pay_scope);
    run(Backend::Service, late_paid_without_the_pay_scope);
}

/// The `pay` answers late, and the wallet settles it in the background: its proof reaches the
/// payee with no call of the host. The next `receive` reports a `sequence` past the one before,
/// moved by the payment's record, so a proof that couldn't be sent goes with the pass a host
/// starts then.
async fn late_paid_in_the_background(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open_held(root.path(), world.clock().clone()));
    account.lookup_silent.store(true, Ordering::SeqCst);
    let (_host, wallet, ..) = Box::pin(enrolled_payer(world, root.path(), account.clone())).await?;
    let (mut shop, request) = Box::pin(requested_by_shop(world, &wallet, draft()?)).await?;
    let attempt = Box::pin(pay_held(&wallet, &request)).await?;
    // The feed is read to its end, and nothing waits to be sent.
    wallet.flush().await?;
    receive(&wallet, 0).await?;
    let before = wallet.receive_and_look_up().await?;
    assert!(!before.more);

    answer(&account, &attempt).await?;
    let mut settled = false;
    for _ in 0..1000 {
        let payments = wallet.payments().await?;
        if matches!(payments[0].stage, PaymentStage::Finished) {
            settled = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(settled, "the late answer was not settled");
    let mut proven = false;
    for _ in 0..1000 {
        Box::pin(shop.receive(None)).await?;
        let sales = shop.payee_activity().await?;
        if sales.first().ok_or("missing sale")?.status == PayeeStatus::ProofReceived {
            proven = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(proven, "the proof did not reach the payee");

    let after = wallet.receive_and_look_up().await?;
    assert_eq!(after.generation, before.generation);
    assert!(after.sequence > before.sequence);
    assert_eq!(account.count(), 1);
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_late_answer_settled_in_the_background_sends_its_proof() {
    run(Backend::Scripted, late_paid_in_the_background);
    run(Backend::Service, late_paid_in_the_background);
}

/// The system freezes the app after the wallet called `pay` and before the host saved the
/// attempt. Past the time the call counts as in flight, the host truthfully knows nothing of the
/// payment: it stays open, and a payment made again is refused, since the first call goes on and
/// pays once the app runs again. Its answer is then recorded once (Paykit spec 7.2).
async fn late_paid_after_a_freeze(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Account::open_held(root.path(), world.clock().clone());
    account.park.store(false, Ordering::SeqCst);
    account.freeze.store(true, Ordering::SeqCst);
    let account = Arc::new(account);
    let (_host, wallet, id, _signer) =
        Box::pin(enrolled_payer(world, root.path(), account.clone())).await?;
    let app: AppId = crate::fixed(id, "app id")?;
    let request = Box::pin(requested(world, &wallet, draft()?)).await?;
    let attempt = Box::pin(pay_held(&wallet, &request)).await?;
    account.flights.set_in_flight(&attempt, false);

    let asked = account.lookups.load(Ordering::SeqCst);
    let resumed = Box::pin(wallet.resume_payments()).await?;
    assert!(account.lookups.load(Ordering::SeqCst) > asked);
    assert!(resumed.iter().all(
        |outcome| matches!(outcome, PaymentOutcome::Pending { attempt_id } if *attempt_id == attempt)
    ));
    let again = wallet
        .pay_request(request.into(), PaymentOptions::default())
        .await?;
    let PaymentDecision::Error { error } = again.decision else {
        return Err("a payment that may still go out was made again".into());
    };
    let (_, failure) = super::refusal::categorized(error).ok_or("an uncategorized refusal")?;
    assert_eq!(failure.code(), "payment_in_progress");
    let entries = wallet.payments().await?;
    let [entry] = entries.as_slice() else {
        return Err("expected one payment".into());
    };
    assert_eq!(entry.attempt_id, attempt);
    assert!(!entry.paid_by_method && !matches!(entry.stage, PaymentStage::Finished));
    assert_eq!(account.calls.load(Ordering::SeqCst), 1);
    assert_eq!(account.count(), 0);

    // The app runs again.
    account.flights.set_in_flight(&attempt, true);
    answer(&account, &attempt).await?;
    recorded_once(&wallet, &app, &account, &attempt).await?;
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_late_answer_after_a_freeze_before_the_host_saved_it_pays_once() {
    run(Backend::Scripted, late_paid_after_a_freeze);
    run(Backend::Service, late_paid_after_a_freeze);
}

/// The user marks `sdk`'s one payment, `attempt`, failed.
async fn marked_failed(sdk: &mut Paykit, attempt: &str) -> TestResult {
    let obligation = sdk.payments().await?[0].obligation;
    let attempt = AttemptId::parse(attempt)?;
    let confirmed = UserConfirmed::new();
    sdk.resolve_attempt(&obligation, attempt, Resolution::Failed, confirmed)
        .await?;
    Ok(())
}

/// The scopes Paykit gives keys to that the test's apps hold.
const KEYED_SCOPES: [&str; 4] = [
    "paykit_pay",
    "paykit_request",
    "paykit_settlements",
    "paykit_contacts",
];

/// A signer that stores an app's scope keys only when the test says so, unlike
/// [`pubky_dispatch_signer`], which stores them before the version that lists them.
fn signer_without_keys(world: &World, name: &str, router: &Router) -> TestResult<TestSigner> {
    let signer = TestSigner::at(
        world.identity(name)?,
        &format!("https://{name}.late.test"),
        world.clock().clone(),
        world.files().clone(),
        ProtocolSpec {
            keyed_scopes: KEYED_SCOPES.map(String::from).into(),
            ..Default::default()
        },
    );
    router.add_dispatch(signer.origin(), signer.dispatch());
    Ok(signer)
}

/// `signer`'s app, holding `scopes`, paying through `account`.
async fn joined(
    signer: &TestSigner,
    router: &Arc<Router>,
    account: &Arc<Account>,
    scopes: AppScopes,
) -> TestResult<Paykit> {
    let keys = signer.identity().app_keys("wallet");
    let request = signer.approve(&keys, &granted(scopes)?)?;
    let transport: Arc<dyn Transport> = router.clone();
    let mut app = Box::pin(Paykit::join(
        signer.env_with(Arc::new(MemoryStore::new()), transport),
        Default::default(),
        request,
        Arc::new(account.rail()),
        Arc::new(RuntimeTimer),
    ))
    .await?;
    Box::pin(app.receive(None)).await?;
    Ok(app)
}

fn granted(scopes: AppScopes) -> TestResult<AppSpec> {
    let asked = scopes.build()?;
    let names: Vec<&str> = asked.scopes.iter().map(String::as_str).collect();
    Ok(AppSpec::new(&names).with_permissions(&asked.permissions))
}

/// As [`late_paid_without_the_pay_scope`], with a wallet that holds `paykit_pay` and waits for
/// its scope keys, which its signer hasn't stored yet: the payer's side of its records waits
/// with them (Dispatch spec 3.5).
async fn late_paid_while_the_payer_side_waits(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    account.lookup_silent.store(true, Ordering::SeqCst);
    account.throw_after_charge.store(true, Ordering::SeqCst);
    let router = Arc::new(Router::new());
    let buyer = signer_without_keys(world, "buyer", &router)?;
    let seller = signer_without_keys(world, "shop", &router)?;
    let mut wallet = joined(&buyer, &router, &account, AppScopes::new().pay()).await?;
    let mut shop = joined(&seller, &router, &account, AppScopes::new().request()).await?;
    wallet
        .app_mut()
        .allow_connect(&seller.identity().public())
        .await?;
    shop.app_mut()
        .allow_connect(&buyer.identity().public())
        .await?;
    let sent = Box::pin(shop.send_request(buyer.identity().public(), draft()?)).await?;
    let request = sent.request.ok_or("missing request")?;
    Box::pin(wallet.receive(None)).await?;
    // The account charges, and its answer is lost.
    Box::pin(wallet.pay_request(&request, PayOptions::default()))
        .await
        .outcome?;
    let attempt = wallet.payments().await?[0].attempt_id.to_text();
    Box::pin(marked_failed(&mut wallet, &attempt)).await?;

    // The wallet's certificate is renewed to read more, in a new data epoch, without its keys.
    let (app, old) = (wallet.app_id(), wallet.app().cert().hash());
    let wider = issue_cert(
        buyer.identity().key(),
        &buyer.identity().app_keys("wallet"),
        &granted(AppScopes::new().pay().request())?,
        world.now_ms().saturating_add(1),
    )?;
    world.advance_ms(1);
    buyer.dispatch().signer_op(OpKind::CertPut {
        target_app_id: app,
        cert: wider.signed().clone(),
    })?;
    let doc = buyer.next_doc(|body| {
        body.apps[0].cert = wider.hash();
        body.renewed.push(RenewedCert {
            app_id: app,
            cert: old,
            until: None,
        });
        body.data_epoch += 1;
    })?;
    Box::pin(wallet.receive(None)).await?;
    let report = Box::pin(wallet.receive(None)).await?;
    assert!(report.scope_keys_awaited);
    let epoch = doc.data_epoch();
    assert!(wallet.app().scope_key(epoch, "paykit_pay").is_none());

    // The method's answer comes after all: it was paid.
    let flights = &account.flights;
    let (answered, answer) = oneshot::channel::<()>();
    let paid = account.paid(&attempt);
    let pay = async move {
        let _ = answer.await;
        Ok(paid)
    };
    let waited = flights.handoff(
        attempt.clone(),
        Some(app),
        [4; 32],
        pay,
        Duration::ZERO,
        false,
    );
    assert!(matches!(waited.await, Waited::StillRunning));
    answered.send(()).map_err(|()| "the payment is gone")?;
    for _ in 0..1000 {
        if keeps_paid(&account, &attempt) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!Box::pin(settle(&mut wallet, flights, &app)).await);
    assert!(
        keeps_paid(&account, &attempt),
        "the late answer was dropped"
    );
    assert!(!wallet.payments().await?[0].paid_by_method);

    // The signer stores the keys.
    let has_keys = |scope: &str| buyer.spec().has_keys(scope);
    for part in seal_bundle_parts(buyer.identity().key(), &wider, 1, epoch, &has_keys)? {
        buyer
            .dispatch()
            .signer_op(OpKind::KeyBundlePut(KeyBundlePut {
                target_app_id: app,
                bundle: part.bundle,
                first_epoch: part.first_epoch,
                last_epoch: part.last_epoch,
            }))?;
    }
    for _ in 0..4 {
        Box::pin(wallet.receive(None)).await?;
    }
    assert!(Box::pin(settle(&mut wallet, flights, &app)).await);
    assert!(flights.late(&attempt).is_none());
    let payments = wallet.payments().await?;
    let [payment] = payments.as_slice() else {
        return Err("expected one payment".into());
    };
    assert!(payment.paid_by_method && payment.stage == Stage::Finished);
    assert_eq!(account.calls.load(Ordering::SeqCst), 1);
    Ok(())
}

#[test]
fn test_late_answer_paid_while_the_payer_side_waits_stays_until_recorded() {
    run(Backend::Scripted, late_paid_while_the_payer_side_waits);
}

/// Another copy of the wallet, restored on another device, takes over while a `pay` still runs
/// here, which then answers that it was paid. This wallet records nothing any more, so it stops
/// trying and keeps the answer. The wallet a restore opens on this device records it with its
/// proof (Dispatch spec 3.6; Paykit spec 7.2).
async fn late_paid_once_another_copy_took_over(world: &World) -> TestResult {
    let (root, other) = (tempfile::tempdir()?, tempfile::tempdir()?);
    let account = Arc::new(Account::open_held(root.path(), world.clock().clone()));
    // Only the late answer says the payment was made.
    account.lookup_silent.store(true, Ordering::SeqCst);
    let (here, wallet, id, _signer) =
        Box::pin(enrolled_payer(world, root.path(), account.clone())).await?;
    let app: AppId = crate::fixed(id.clone(), "app id")?;
    let request = Box::pin(requested(world, &wallet, draft()?)).await?;
    let attempt = Box::pin(pay_held(&wallet, &request)).await?;
    let backup = wallet.backup().await?;
    let copy = host(world, other.path(), account.clone())
        .restore(id.clone(), backup)
        .await?;
    receive(&copy, 0).await?;
    let newest = copy.backup().await?;
    copy.shutdown().await?;
    assert!(wallet.receive_and_look_up().await?.stopped);
    assert!(wallet.paused().await?.is_some());

    answer(&account, &attempt).await?;
    assert!(settled(&wallet, &app).await?, "a paused wallet tries again");
    assert!(
        keeps_paid(&account, &attempt),
        "the late answer was dropped"
    );
    assert!(proofs(&wallet, &attempt).await?.is_empty());
    wallet.shutdown().await?;

    let back = here.restore(id, newest).await?;
    receive(&back, 0).await?;
    reconcile(&back).await?;
    recorded_once(&back, &app, &account, &attempt).await?;
    back.shutdown().await?;
    Ok(())
}

#[test]
fn test_late_answer_paid_in_a_paused_wallet_kept_for_the_restore_here() {
    run(Backend::Scripted, late_paid_once_another_copy_took_over);
    run(Backend::Service, late_paid_once_another_copy_took_over);
}

/// How far a restored wallet is when the late answer of a payment its journal lacks comes.
#[derive(Clone, Copy, PartialEq)]
enum Restored {
    /// Before the restore's reconciliation.
    Read,
    /// After it ended, the payment left in doubt.
    Reconciled,
    /// After the user then marked the payment failed.
    MarkedFailed,
}

/// The wallet is restored in this process, into a new store, from a backup older than a
/// payment whose `pay` still runs, so its journal doesn't hold the payment. The `pay` then
/// answers that it was paid. A reconciliation while it counted as in flight (`in_flight`) has
/// the journal hold the payment, so the wallet records the answer by itself. Otherwise the
/// answer stays, with no resume to try again, and no second payment goes. The next
/// reconciliation then records the payment with its proof, whatever the user said of it, and
/// lets the answer go (Paykit spec 7.1, No new attempt once paid; 7.2, "What a restore loses";
/// 7.3).
async fn late_paid_without_an_entry(world: &World, at: Restored, in_flight: bool) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(
        Account::open_held(root.path(), world.clock().clone()).with_history_lost_at_restore(),
    );
    account.lookup_silent.store(true, Ordering::SeqCst);
    let (_host, wallet, id, _signer) =
        Box::pin(enrolled_payer(world, root.path(), account.clone())).await?;
    let app: AppId = crate::fixed(id.clone(), "app id")?;
    let request = Box::pin(requested(world, &wallet, draft()?)).await?;
    let backup = wallet.backup().await?;
    let attempt = Box::pin(pay_held(&wallet, &request)).await?;
    account.flights.set_in_flight(&attempt, in_flight);
    wallet.shutdown().await?;
    let directory = tempfile::tempdir()?;
    let restored = host(world, directory.path(), account.clone())
        .restore(id, backup)
        .await?;
    receive(&restored, 0).await?;
    if at != Restored::Read {
        let report = reconcile(&restored).await?;
        finish(&restored).await?;
        let [doubtful] = report.doubtful.as_slice() else {
            return Err("expected one payment in doubt".into());
        };
        if at == Restored::MarkedFailed {
            let failed = ConfirmedResolution::Failed;
            let first = doubtful.attempts[0].clone();
            restored.resolve_confirmed_attempt(first, failed).await?;
        }
    }
    let held = at != Restored::Read && in_flight;
    assert_eq!(restored.payments().await?.len(), usize::from(held));

    answer(&account, &attempt).await?;
    assert!(settled(&restored, &app).await?);
    assert_eq!(keeps_paid(&account, &attempt), !held);
    let told = restored.payment_outcomes().await?;
    assert_eq!(told.len(), usize::from(held));
    assert_eq!(proofs(&restored, &attempt).await?.len(), told.len());
    if at != Restored::Read {
        let again =
            Box::pin(restored.pay_request(request.into(), PaymentOptions::default())).await?;
        let PaymentDecision::Error { error } = again.decision else {
            return Err("a second payment was not refused".into());
        };
        let (_, failure) =
            super::refusal::categorized(error).ok_or("expected a categorized refusal")?;
        let refused = match at {
            Restored::Reconciled if !held => "payment_in_progress",
            _ => "already_paid",
        };
        assert_eq!(failure.code(), refused);
        assert_eq!(keeps_paid(&account, &attempt), !held);
        assert_eq!(account.calls.load(Ordering::SeqCst), 1);
    }
    reconcile(&restored).await?;
    // The wallet's worker settles after the reconciliation, before this next call.
    assert_eq!(restored.payments().await?.len(), 1);
    assert!(
        account.flights.late(&attempt).is_none(),
        "the recorded answer was kept"
    );
    recorded_once(&restored, &app, &account, &attempt).await?;
    restored.shutdown().await?;
    Ok(())
}

async fn late_paid_before_the_reconciliation(world: &World) -> TestResult {
    late_paid_without_an_entry(world, Restored::Read, true).await
}

async fn late_paid_after_the_reconciliation(world: &World) -> TestResult {
    late_paid_without_an_entry(world, Restored::Reconciled, false).await
}

async fn late_paid_in_flight_at_the_reconciliation(world: &World) -> TestResult {
    late_paid_without_an_entry(world, Restored::Reconciled, true).await
}

async fn late_paid_in_flight_then_marked_failed(world: &World) -> TestResult {
    late_paid_without_an_entry(world, Restored::MarkedFailed, true).await
}

async fn late_paid_after_marked_failed(world: &World) -> TestResult {
    late_paid_without_an_entry(world, Restored::MarkedFailed, false).await
}

#[test]
fn test_late_answer_paid_without_an_entry_recorded_by_the_restores_reconciliation() {
    run(Backend::Scripted, late_paid_before_the_reconciliation);
    run(Backend::Service, late_paid_before_the_reconciliation);
}

#[test]
fn test_late_answer_paid_without_an_entry_recorded_by_a_later_reconciliation() {
    run(Backend::Scripted, late_paid_after_the_reconciliation);
    run(Backend::Service, late_paid_after_the_reconciliation);
}

#[test]
fn test_late_answer_paid_in_flight_at_the_reconciliation_recorded_by_the_wallet_itself() {
    run(Backend::Scripted, late_paid_in_flight_at_the_reconciliation);
    run(Backend::Service, late_paid_in_flight_at_the_reconciliation);
    run(Backend::Scripted, late_paid_in_flight_then_marked_failed);
    run(Backend::Service, late_paid_in_flight_then_marked_failed);
}

#[test]
fn test_late_answer_paid_without_an_entry_recorded_once_marked_failed() {
    run(Backend::Scripted, late_paid_after_marked_failed);
    run(Backend::Service, late_paid_after_marked_failed);
}

/// The `pay` answers that it was paid only once its claim's window is over: the resume that
/// finishes the payment prunes it from the journal too. The answer goes with it, and no resume
/// is tried again.
async fn late_paid_past_its_window(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open_held(root.path(), world.clock().clone()));
    account.lookup_silent.store(true, Ordering::SeqCst);
    let (_host, wallet, id, _signer) =
        Box::pin(enrolled_payer(world, root.path(), account.clone())).await?;
    let app: AppId = crate::fixed(id, "app id")?;
    let deadline = world.now_ms().saturating_add(DAY_MS);
    let draft = draft()?.with_payment_deadline_ms(deadline);
    let request = Box::pin(requested(world, &wallet, draft)).await?;
    let attempt = Box::pin(pay_held(&wallet, &request)).await?;
    world.advance_ms(32 * DAY_MS);
    receive(&wallet, 0).await?;
    assert_eq!(wallet.payments().await?.len(), 1);

    answer(&account, &attempt).await?;
    assert!(settled(&wallet, &app).await?);
    assert!(wallet.payments().await?.is_empty());
    assert!(
        account.flights.late(&attempt).is_none(),
        "the answer of a pruned payment was kept"
    );
    assert_eq!(account.calls.load(Ordering::SeqCst), 1);
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_late_answer_paid_past_its_window_goes_with_its_entry() {
    run(Backend::Scripted, late_paid_past_its_window);
}

/// A late "failed" is recorded once the journal shows the attempt over, never by an entry still
/// at a stage before its handoff, as a restore brings one back.
async fn late_failed_by_stage(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open_held(root.path(), world.clock().clone()));
    let (_host, wallet, _id, _signer) =
        Box::pin(enrolled_payer(world, root.path(), account.clone())).await?;
    let request = Box::pin(requested(world, &wallet, draft()?)).await?;
    let attempt = Box::pin(pay_held(&wallet, &request)).await?;
    let payments = wallet.lend(async |sdk| sdk.payments().await).await??;
    let [entry] = payments.as_slice() else {
        return Err("expected one payment".into());
    };
    for (stage, over) in [
        (Stage::Recorded, false),
        (Stage::Attempted, false),
        (Stage::Paying, false),
        (Stage::RailFailed, true),
        (Stage::Finished, true),
        (Stage::Abandoned, true),
    ] {
        let mut entry = entry.clone();
        entry.stage = stage;
        let recorded = journaled(&Ok(MethodOutcome::Failed), &entry);
        assert_eq!(recorded, over, "{stage:?}");
    }
    answer(&account, &attempt).await?;
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_late_answer_failed_recorded_only_once_the_attempt_is_over() {
    run(Backend::Scripted, late_failed_by_stage);
}

/// The held `pay` answers, paid, while a resume reads the history, which still holds `listed`
/// from before that answer. The older read doesn't fail the payment: the same resume journals
/// the kept proof. A `Pending` read is still kept as the history listing the attempt (Paykit
/// spec 7.1, No new attempt once paid; 7.2).
async fn late_paid_while_the_history_is_read(
    world: &World,
    listed: Option<MethodOutcome>,
) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open_held(root.path(), world.clock().clone()));
    account.lookup_silent.store(true, Ordering::SeqCst);
    let (_host, wallet, id, _signer) =
        Box::pin(enrolled_payer(world, root.path(), account.clone())).await?;
    let app: AppId = crate::fixed(id, "app id")?;
    let request = Box::pin(requested(world, &wallet, draft()?)).await?;
    let attempt = Box::pin(pay_held(&wallet, &request)).await?;

    // The call outlives its in-flight window, so a resume asks the history.
    account.flights.set_in_flight(&attempt, false);
    let pending = matches!(listed, Some(MethodOutcome::Pending));
    *account.answers_in_lookup.lock().unwrap() = Some(listed);
    let outcomes = Box::pin(wallet.resume_payments()).await?;
    assert!(account.answers_in_lookup.lock().unwrap().is_none());
    assert!(
        matches!(
            outcomes.as_slice(),
            [PaymentOutcome::Paid { attempt_id, .. }] if *attempt_id == attempt
        ),
        "the resume didn't report the payment made"
    );
    assert!(DeviceStore::values_with(root.path(), r#""method_failed":true"#).is_empty());
    let told = wallet.payment_outcomes().await?;
    assert!(
        matches!(
            told.as_slice(),
            [PaymentOutcome::Paid { attempt_id, .. }] if *attempt_id == attempt
        ),
        "the wallet doesn't hold the payment as made"
    );
    let listings = DeviceStore::values_with(root.path(), r#""history_listed":true"#);
    assert_eq!(!listings.is_empty(), pending);
    recorded_once(&wallet, &app, &account, &attempt).await?;
    wallet.shutdown().await?;
    Ok(())
}

async fn late_paid_over_nothing_listed(world: &World) -> TestResult {
    late_paid_while_the_history_is_read(world, None).await
}

async fn late_paid_over_a_failure_listed(world: &World) -> TestResult {
    late_paid_while_the_history_is_read(world, Some(MethodOutcome::Failed)).await
}

async fn late_paid_over_a_payment_listed_running(world: &World) -> TestResult {
    late_paid_while_the_history_is_read(world, Some(MethodOutcome::Pending)).await
}

#[test]
fn test_late_answer_paid_stands_over_a_history_read_before_it() {
    for backend in [Backend::Scripted, Backend::Service] {
        run(backend, late_paid_over_nothing_listed);
        run(backend, late_paid_over_a_failure_listed);
        run(backend, late_paid_over_a_payment_listed_running);
    }
}

/// A way to the Dispatch that has the held `pay` answer, paid, at the first claim read after
/// the history was asked: once that read has its answer, and before the wallet gets it.
struct AnswersAtTheClaim {
    inner: Arc<dyn Transport>,
    account: Arc<Account>,
    /// The attempt whose `pay` is held, until it answers.
    held: Mutex<Option<String>>,
}

impl Transport for AnswersAtTheClaim {
    fn sleep(&self, ms: u64) -> BoxFuture<'static, ()> {
        self.inner.sleep(ms)
    }

    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        let of_a_claim = request.method == "GET" && request.path_and_query.contains("/claims/");
        Box::pin(async move {
            let read = self.inner.send(request).await;
            if of_a_claim && self.account.lookups.load(Ordering::SeqCst) > 0 {
                let held = self.held.lock().unwrap().take();
                if let Some(attempt) = held {
                    let answered = answer(&self.account, &attempt).await.is_ok();
                    assert!(answered && keeps_paid(&self.account, &attempt));
                }
            }
            read
        })
    }
}

/// The history shows the payment failed while its `pay` still runs, and the `pay` answers,
/// paid, after the resume read that history and before it writes the failure: the payment is
/// recorded paid, never failed (Paykit spec 7.1, No new attempt once paid; 7.2).
async fn late_paid_before_the_failure_is_written(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open_held(root.path(), world.clock().clone()));
    account.lookup_failed.store(true, Ordering::SeqCst);
    let (enrolled, wallet, id, _signer) =
        Box::pin(enrolled_payer(world, root.path(), account.clone())).await?;
    wallet.shutdown().await?;
    drop(wallet);
    let mut enrolled = Arc::into_inner(enrolled).ok_or("unique host handle")?;
    let claims = Arc::new(AnswersAtTheClaim {
        inner: enrolled.transport.clone(),
        account: account.clone(),
        held: Mutex::default(),
    });
    enrolled.transport = claims.clone();
    let wallet = Arc::new(enrolled).load(id.clone()).await?;
    let app: AppId = crate::fixed(id, "app id")?;
    let request = Box::pin(requested(world, &wallet, draft()?)).await?;
    let attempt = Box::pin(pay_held(&wallet, &request)).await?;

    // The call outlives its in-flight window, so a resume asks the history.
    account.flights.set_in_flight(&attempt, false);
    account.lookups.store(0, Ordering::SeqCst);
    *claims.held.lock().unwrap() = Some(attempt.clone());
    let outcomes = Box::pin(wallet.resume_payments()).await?;
    assert!(claims.held.lock().unwrap().is_none(), "no claim was read");
    assert!(
        matches!(
            outcomes.as_slice(),
            [PaymentOutcome::Paid { attempt_id, .. }] if *attempt_id == attempt
        ),
        "the resume didn't report the payment made"
    );
    assert!(DeviceStore::values_with(root.path(), r#""failed_on_claim":true"#).is_empty());
    recorded_once(&wallet, &app, &account, &attempt).await?;
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_late_answer_paid_stands_over_a_failure_not_written_yet() {
    run(Backend::Scripted, late_paid_before_the_failure_is_written);
    run(Backend::Service, late_paid_before_the_failure_is_written);
}

/// The held `pay` answers, paid, while a resume reads the history, which holds nothing: the
/// resume is answered with the kept `Paid`, not by a second `pay`. The store then refuses the
/// write of its proof. The answer stays, and once the store takes writes the journal records
/// that proof and time and the answer goes (Paykit spec 7.1, No new attempt once paid; 7.2).
async fn late_paid_to_a_resume_the_store_refuses(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open_held(root.path(), world.clock().clone()));
    account.lookup_silent.store(true, Ordering::SeqCst);
    let marker = "late-answer-to-a-resume";
    *account.proof_members.lock().unwrap() = format!(r#","note":"{marker}""#);
    let paid_at = world.now_ms();
    *account.paid_at_ms.lock().unwrap() = Some(paid_at);
    let (_host, wallet, id, _signer) =
        Box::pin(enrolled_payer(world, root.path(), account.clone())).await?;
    let app: AppId = crate::fixed(id, "app id")?;
    let request = Box::pin(requested(world, &wallet, draft()?)).await?;
    let attempt = Box::pin(pay_held(&wallet, &request)).await?;

    // The call outlives its in-flight window, so the resume asks the history.
    account.flights.set_in_flight(&attempt, false);
    *account.answers_in_lookup.lock().unwrap() = Some(None);
    DeviceStore::refuse_values_with(root.path(), Some(marker));
    let resumed = Box::pin(wallet.resume_payments()).await;
    assert!(account.answers_in_lookup.lock().unwrap().is_none());
    // Only the write of the kept proof is refused, so the resume was answered with it.
    assert!(matches!(resumed, Err(WalletError::Storage { .. })));
    assert_eq!(account.calls.load(Ordering::SeqCst), 1);
    assert!(
        keeps_paid(&account, &attempt),
        "the late answer was dropped"
    );
    assert!(!wallet.payments().await?[0].paid_by_method);
    assert!(!settled(&wallet, &app).await?);
    assert!(
        keeps_paid(&account, &attempt),
        "the late answer was dropped"
    );

    DeviceStore::refuse_values_with(root.path(), None);
    recorded_once(&wallet, &app, &account, &attempt).await?;
    let journal = DeviceStore::values_with(root.path(), r#""rail_proof":{"#);
    let [entry] = journal.as_slice() else {
        return Err("expected one journal entry holding a proof".into());
    };
    let entry: serde_json::Value = serde_json::from_str(entry)?;
    let proof = serde_json::json!({ "payment": attempt, "note": marker });
    assert_eq!(entry["d"]["rail_proof"], proof);
    assert_eq!(entry["d"]["paid_at_ms"], paid_at);
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_late_answer_paid_to_a_resume_stays_until_the_store_takes_it() {
    run(Backend::Scripted, late_paid_to_a_resume_the_store_refuses);
    run(Backend::Service, late_paid_to_a_resume_the_store_refuses);
}

/// The user signs out while a late answer is kept: it goes with the wallet.
async fn leave_with_a_late_answer(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (_host, wallet, id, _signer) =
        Box::pin(enrolled_payer(world, root.path(), account.clone())).await?;
    let app: AppId = crate::fixed(id, "app id")?;
    // Of a payment the journal lacks, so no resume records it.
    let attempt = AttemptId::generate()?.to_text();
    let (answered, pay) = oneshot::channel::<MethodOutcome>();
    let pay = async move {
        pay.await.map_err(|_| MethodError::Unknown {
            reason: "gone".into(),
        })
    };
    let flights = &account.flights;
    let waited = flights.handoff(
        attempt.clone(),
        Some(app),
        [4; 32],
        pay,
        Duration::ZERO,
        false,
    );
    assert!(matches!(waited.await, Waited::StillRunning));
    assert!(answered.send(account.paid(&attempt)).is_ok());
    for _ in 0..1000 {
        if keeps_paid(&account, &attempt) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(settled(&wallet, &app).await?);
    assert!(keeps_paid(&account, &attempt));
    wallet.leave_dispatch(5_000).await?;
    assert!(flights.late(&attempt).is_none());
    Ok(())
}

#[test]
fn test_late_answer_goes_when_the_user_signs_out() {
    run(Backend::Scripted, leave_with_a_late_answer);
}
