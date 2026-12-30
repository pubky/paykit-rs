//! An app the identity's signer removed, as a host sees it (Dispatch spec 12.2).

use super::{
    delivered,
    method::Account,
    periods::{receive, Wallets},
    refusal::categorized,
    signer::serving,
    statement::reopen_faulty,
    swap::QID,
    wallet::{enrolled_payer, enrolled_wallet, host, load_app, run},
};
use crate::{
    fixed, wallet::settle, NativeWallet, PaymentDecision, PaymentOptions, PaymentResult,
    PeriodPriceChoice, PrivateListEndpoint, PushPlatform, RequestId, WalletError, WalletHost,
    WalletPushRelay, WalletScopes,
};
use pubky_dispatch_client::{
    app::{AppError, HomeserverReader, Refusal},
    store::Fault,
    transport::{BoxFuture, FirstSend, Request, Response, Transport, TransportError},
};
use pubky_dispatch_core::enc::pubky_id;
use pubky_dispatch_harness::{Backend, World};
use pubky_dispatch_signer::UserConfirmed;
use std::{
    error::Error,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// A host's Homeserver reader while `answers` is set. Otherwise it refuses every read, as one
/// that reads through the user's session does once that session is revoked.
struct Reads {
    files: Arc<dyn HomeserverReader>,
    answers: Arc<AtomicBool>,
}

impl HomeserverReader for Reads {
    fn get(
        &self,
        identity: [u8; 32],
        path: String,
        limit_ms: Option<u64>,
    ) -> BoxFuture<'_, Result<Option<Vec<u8>>, TransportError>> {
        if self.answers.load(Ordering::SeqCst) {
            return self.files.get(identity, path, limit_ms);
        }
        Box::pin(async { Err(TransportError::Refused("the session is revoked".into())) })
    }
}

/// `wallet` closed and opened again, reading the Homeserver through [`Reads`].
async fn restarted(
    host: &WalletHost,
    wallet: Arc<NativeWallet>,
    answers: &Arc<AtomicBool>,
) -> TestResult<Arc<NativeWallet>> {
    let id = fixed(wallet.app_id().await?, "app id")?;
    wallet.shutdown().await?;
    let opened = host.open_wallet(id, async |mut env| {
        env.homeserver = Arc::new(Reads {
            files: Arc::clone(&env.homeserver),
            answers: Arc::clone(answers),
        });
        Ok(load_app(host, env, id).await?)
    });
    Ok(opened.await?)
}

#[track_caller]
pub(super) fn told<T>(result: Result<T, WalletError>, case: &str, code: &str) {
    let Err(error) = result else {
        panic!("expected {code}");
    };
    let shown = format!("{error:?}");
    let (told, failure) = categorized(error).unwrap_or_else(|| panic!("{shown}"));
    assert_eq!((told, failure.code().as_str()), (case, code));
}

async fn session_revoked_too(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (host, wallet, id, mut signer) =
        Box::pin(enrolled_payer(world, root.path(), account)).await?;
    let answers = Arc::new(AtomicBool::new(true));
    let mut wallet = restarted(&host, wallet, &answers).await?;
    Box::pin(wallet.receive_and_look_up()).await?;

    // The signer removes the app, publishes that, and revokes the app's session with it. A
    // reader that needs the session hides the proof, however often the wallet reads, also
    // after a restart: the Dispatch's refusal is all it can tell.
    let id = fixed(id, "app id")?;
    Box::pin(signer.revoke(id, None, UserConfirmed::shown_and_confirmed())).await?;
    answers.store(false, Ordering::SeqCst);
    for _ in 0..2 {
        for _ in 0..3 {
            let read = Box::pin(wallet.receive_and_look_up()).await;
            told(read, "recovery", "dispatch_not_current");
        }
        wallet = restarted(&host, wallet, &answers).await?;
    }

    // The first receive after the host reads `/pub/` publicly tells the removal, and from then
    // on every call does, also after a restart with no Homeserver at all.
    answers.store(true, Ordering::SeqCst);
    told(
        Box::pin(wallet.receive_and_look_up()).await,
        "needs_user",
        "app_removed",
    );
    // It stays the answer once the client itself is gone, as after a read of its own.
    let client =
        Box::pin(wallet.lend(async |app| app.app_mut().receive_and_look_up(None).await)).await??;
    assert!(client.stopped);
    let gone = wallet
        .lend(async |app| app.app_mut().flush_cursor().await)
        .await?;
    assert!(
        matches!(gone, Err(AppError::Refused(Refusal::Gone))),
        "{gone:?}"
    );
    for _ in 0..2 {
        told(
            Box::pin(wallet.receive_and_look_up()).await,
            "needs_user",
            "app_removed",
        );
    }
    answers.store(false, Ordering::SeqCst);
    wallet = restarted(&host, wallet, &answers).await?;
    told(
        Box::pin(wallet.receive_and_look_up()).await,
        "needs_user",
        "app_removed",
    );
    let peer = world.identity("blocked-peer")?.public();
    // Told first, though this wallet never held `paykit_manage_contacts`.
    for refused in [
        wallet.block(peer.into()).await,
        wallet.keep_peer(peer.into()).await,
        wallet.remove_kept_peer(peer.into()).await,
        wallet.remove_reply(peer.into()).await,
        wallet.keep_peers(vec![peer.into()]).await.map(drop),
        wallet.remove_peers(vec![peer.into()]).await.map(drop),
        wallet.queue_lists(Vec::new()).await.map(drop),
    ] {
        told(refused, "needs_user", "app_removed");
    }
    told(
        wallet
            .sign_statement("example/v1/link".into(), vec![vec![1]])
            .await,
        "needs_user",
        "app_removed",
    );
    assert!(wallet.payments().await?.is_empty());
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_removed_app_is_told_once_its_document_reads_without_the_session() {
    run(Backend::Scripted, session_revoked_too);
    run(Backend::Service, session_revoked_too);
}

async fn block_first(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let scopes = WalletScopes {
        pay: true,
        manage_contacts: true,
        ..Default::default()
    };
    let (_, wallet, id, mut signer) =
        Box::pin(enrolled_wallet(world, root.path(), account, scopes, None)).await?;
    Box::pin(wallet.receive_and_look_up()).await?;
    let id = fixed(id, "app id")?;
    let peer = world.identity("blocked-peer")?.public();
    Box::pin(signer.revoke(id, None, UserConfirmed::shown_and_confirmed())).await?;
    told(wallet.block(peer.into()).await, "needs_user", "app_removed");
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_removed_app_is_told_by_a_contact_change_before_any_receive() {
    run(Backend::Scripted, block_first);
    run(Backend::Service, block_first);
}

/// A call for many contacts is the first thing the Dispatch refuses the app: each contact is told
/// the removal, and the wallet knows it from then on, also after a restart.
async fn many_contacts_first(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let scopes = WalletScopes {
        pay: true,
        manage_contacts: true,
        ..Default::default()
    };
    let (host, wallet, id, mut signer) =
        Box::pin(enrolled_wallet(world, root.path(), account, scopes, None)).await?;
    Box::pin(wallet.receive_and_look_up()).await?;
    let app_id = fixed(id.clone(), "app id")?;
    Box::pin(signer.revoke(app_id, None, UserConfirmed::shown_and_confirmed())).await?;
    let mut peers = Vec::new();
    for n in 0..20 {
        peers.push(world.identity(&format!("many-{n}"))?.public().into());
    }
    for added in wallet.keep_peers(peers).await? {
        let told_of = added.error.map_or(Ok(()), Err);
        told(told_of, "needs_user", "app_removed");
    }
    let sign = async |wallet: &NativeWallet| {
        let signed = wallet.sign_statement("example/v1/link".into(), vec![vec![1]]);
        told(signed.await, "needs_user", "app_removed");
    };
    sign(&wallet).await;
    wallet.shutdown().await?;
    let wallet = host.load(id).await?;
    sign(&wallet).await;
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_removed_app_is_told_by_a_call_for_many_contacts() {
    run(Backend::Scripted, many_contacts_first);
}

/// The reply grant of a queued swap request is the first thing the Dispatch refuses the app. The
/// flush tells the removal and looks no other provider up, and the wallet signs nothing more.
async fn flush_first(world: &World, looks_up_another: bool) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let scopes = WalletScopes {
        pay: true,
        swap: true,
        ..Default::default()
    };
    let (host, wallet, id, mut signer) =
        Box::pin(enrolled_wallet(world, root.path(), account, scopes, None)).await?;
    Box::pin(receive(&wallet)).await?;
    // The provider refuses the request, which waits on with its `identity.json` read.
    serving(world, "provider").await?;
    let provider = pubky_id(&world.identity("provider")?.public());
    wallet.swap_request_status(provider, QID.into()).await?;
    wallet.flush().await?;
    let another = world.identity("another-provider")?.public();
    if looks_up_another {
        let another = pubky_id(&another);
        wallet.swap_request_status(another, QID.into()).await?;
    }
    let app_id = fixed(id.clone(), "app id")?;
    Box::pin(signer.revoke(app_id, None, UserConfirmed::shown_and_confirmed())).await?;

    let flushed = wallet.flush().await;
    assert_eq!(world.files().identity_reads(&another), 0);
    told(flushed, "needs_user", "app_removed");
    let sign = async |wallet: &NativeWallet| {
        let fields = vec![vec![1]];
        let signed = wallet.sign_statement("example/v1/link".into(), fields);
        told(signed.await, "needs_user", "app_removed");
    };
    sign(&wallet).await;
    wallet.shutdown().await?;
    let wallet = host.load(id).await?;
    sign(&wallet).await;
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_removed_app_is_told_by_a_flush_of_swap_requests() {
    run(Backend::Scripted, async |world: &World| {
        flush_first(world, false).await
    });
    run(Backend::Service, async |world: &World| {
        flush_first(world, false).await
    });
}

#[test]
fn test_removed_app_looks_up_no_provider() {
    run(Backend::Scripted, async |world: &World| {
        flush_first(world, true).await
    });
}

/// The wallet's way out, which counts what it sends and can be cut.
struct Line {
    inner: Arc<dyn Transport>,
    sent: AtomicUsize,
    cut: AtomicBool,
}

impl Transport for Line {
    fn sleep(&self, ms: u64) -> BoxFuture<'static, ()> {
        self.inner.sleep(ms)
    }

    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        self.sent.fetch_add(1, Ordering::SeqCst);
        if self.cut.load(Ordering::SeqCst) {
            return Box::pin(async { Err(TransportError::Connect("cut".into())) });
        }
        self.inner.send(request)
    }

    fn send_before<'a>(
        &'a self,
        request: Request,
        first: &'a FirstSend,
    ) -> BoxFuture<'a, Result<Response, TransportError>> {
        self.sent.fetch_add(1, Ordering::SeqCst);
        if self.cut.load(Ordering::SeqCst) {
            return Box::pin(async { Err(TransportError::Connect("cut".into())) });
        }
        self.inner.send_before(request, first)
    }
}

/// `wallet` closed and opened again on `line`, with no Homeserver while the line is cut.
async fn on_line(
    host: &WalletHost,
    wallet: Arc<NativeWallet>,
    line: &Arc<Line>,
) -> TestResult<Arc<NativeWallet>> {
    let id = fixed(wallet.app_id().await?, "app id")?;
    wallet.shutdown().await?;
    let opened = host.open_wallet(id, async |mut env| {
        env.transport = Arc::clone(line) as Arc<dyn Transport>;
        env.homeserver = Arc::new(Reads {
            files: Arc::clone(&env.homeserver),
            answers: Arc::new(AtomicBool::new(!line.cut.load(Ordering::SeqCst))),
        });
        Ok(load_app(host, env, id).await?)
    });
    Ok(opened.await?)
}

/// The code `result` failed with, `None` where it didn't.
fn code<T>(result: Result<T, WalletError>) -> Option<String> {
    let (_, failure) = categorized(result.err()?)?;
    Some(failure.code())
}

/// Every call here needs the approval, and a removed app is refused it as removed.
async fn refuses_acting(wallet: &Arc<NativeWallet>, peer: [u8; 32]) {
    let provider = pubky_id(&peer);
    let relay = || WalletPushRelay {
        origin: "https://relay.example".into(),
        platform: PushPlatform::Fcm,
    };
    macro_rules! refused {
        ($($call:ident($($given:expr),*),)+) => {$(
            let answer = code(Box::pin(Arc::clone(wallet).$call($($given),*)).await);
            assert_eq!(answer.as_deref(), Some("app_removed"), stringify!($call));
        )+};
    }
    refused![
        receive(),
        feed_wait(1),
        flush(),
        update_own_record(),
        keep_peer(peer.into()),
        remove_kept_peer(peer.into()),
        remove_reply(peer.into()),
        keep_peers(vec![peer.into()]),
        remove_peers(vec![peer.into()]),
        queue_lists(Vec::new()),
        block(peer.into()),
        unblock(peer.into()),
        allow_list(),
        allow_connect(peer.into()),
        register_push(relay(), "https://relay.example/push".into(), "token".into()),
        reregister_push(relay()),
        rotate_push_key(relay()),
        unregister_push(),
        resume_payments(),
        reconcile(),
        finish_reconciliation(),
        finish_swap_reconciliation(),
        paused(),
        account_loss(),
        swap_request_status(provider.clone(), QID.into()),
        swap_request_list(provider.clone(), None, None, true),
        swap_read_record(provider.clone(), QID.into()),
        sign_statement("example/v1/link".into(), vec![vec![1]]),
    ];
}

/// Every call here reads what the wallet holds, and answers in a removed app too.
async fn reads_what_it_holds(wallet: &NativeWallet, peer: [u8; 32]) {
    macro_rules! reads {
        ($($call:ident($($given:expr),*),)+) => {$(
            if let Err(error) = Box::pin(wallet.$call($($given),*)).await {
                panic!("{}: {error:?}", stringify!($call));
            }
        )+};
    }
    reads![
        payments(),
        payment_outcomes(),
        requests(),
        recurring_requests(),
        request_lists(),
        payment(paykit_lib::AttemptId::from_bytes([7; 16]).to_text()),
        payee_activity(),
        message_delivery("unknown".into()),
        message_delivery_after_try("unknown".into()),
        notices(),
        allowances(),
        held_lists(),
        lists_waiting_for_endpoints(),
        publication_conflicts(),
        divergent_records(),
        blocked_counterparties(),
        admits(peer.into()),
        has_unjudged_message_from(peer.into()),
        own_public_endpoints(),
        restore_state(),
        recovery_required(),
        unacknowledged_events(),
        swap_records(),
        identity(),
    ];
    assert!(wallet.swap_held().await.is_ok_and(|held| held.is_empty()));
    // Read as in any app: a request the wallet doesn't hold isn't found.
    let unknown = RequestId {
        payee: peer.into(),
        request_hash: vec![7; 32],
    };
    let not_found = |error: Option<WalletError>| {
        let failure = error.and_then(categorized);
        assert!(failure.is_some_and(|(_, failure)| failure.code() == "not_found"));
    };
    not_found(wallet.request(unknown.clone()).await.err());
    not_found(wallet.recurring_request(unknown).await.err());
}

async fn acts_no_more(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let scopes = WalletScopes {
        pay: true,
        request: true,
        allowance: true,
        manage_contacts: true,
        swap: true,
        ..Default::default()
    };
    let (host, wallet, id, mut signer) =
        Box::pin(enrolled_wallet(world, root.path(), account, scopes, None)).await?;
    let line = Arc::new(Line {
        inner: Arc::clone(&host.transport),
        sent: AtomicUsize::new(0),
        cut: AtomicBool::new(false),
    });
    let mut wallet = on_line(&host, wallet, &line).await?;
    Box::pin(receive(&wallet)).await?;
    let id = fixed(id, "app id")?;
    let peer = world.identity("blocked-peer")?.public();
    Box::pin(signer.revoke(id, None, UserConfirmed::shown_and_confirmed())).await?;

    // A refused call finds the removal on the Homeserver. The client doesn't know it, and still
    // takes this app for current: nothing it could sign or send goes out all the same.
    told(wallet.block(peer.into()).await, "needs_user", "app_removed");
    for restarted in [false, true] {
        if restarted {
            line.cut.store(true, Ordering::SeqCst);
            wallet = on_line(&host, wallet, &line).await?;
        }
        let listed = wallet
            .lend(async |app| app.app().own_identity().listed_cert(&id).is_some())
            .await?;
        assert!(listed);
        // The first backup after a load looks whether another copy of the app took over, so it
        // waits for the network (Dispatch spec 3.6).
        let backup = code(Box::pin(wallet.backup()).await);
        assert_eq!(backup.as_deref(), restarted.then_some("transport"));
        let sent = line.sent.load(Ordering::SeqCst);
        refuses_acting(&wallet, peer).await;
        reads_what_it_holds(&wallet, peer).await;
        assert_eq!(line.sent.load(Ordering::SeqCst), sent);
    }
    // Its answer, that the app isn't current, is enough: nothing takes over from such an app.
    line.cut.store(false, Ordering::SeqCst);
    let backup = Box::pin(wallet.backup()).await?;
    assert!(paykit_sdk::PaykitBackup::from_bytes(&backup).is_ok());
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_removed_app_is_refused_every_call_that_acts_and_still_reads() {
    run(Backend::Scripted, acts_no_more);
    run(Backend::Service, acts_no_more);
}

async fn mark_unknown(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let scopes = WalletScopes {
        pay: true,
        manage_contacts: true,
        ..Default::default()
    };
    let (host, wallet, id, mut signer) =
        Box::pin(enrolled_wallet(world, root.path(), account, scopes, None)).await?;
    let (wallet, store) = reopen_faulty(&host, wallet, Fault::None).await?;
    Box::pin(wallet.receive_and_look_up()).await?;
    let id = fixed(id, "app id")?;
    let peer = world.identity("blocked-peer")?.public();
    Box::pin(signer.revoke(id, None, UserConfirmed::shown_and_confirmed())).await?;
    // The commit that keeps the removal applies, and its answer is lost.
    store.apply_put_once_as_unknown(b"p/paykit/rm");
    drop(store);
    told(wallet.block(peer.into()).await, "needs_user", "app_removed");
    told(
        wallet
            .sign_statement("example/v1/link".into(), vec![vec![1]])
            .await,
        "needs_user",
        "app_removed",
    );
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_removed_app_signs_nothing_while_its_mark_is_unknown() {
    run(Backend::Scripted, mark_unknown);
    run(Backend::Service, mark_unknown);
}

/// The payment calls of the bindings.
#[derive(Clone, Copy, Debug)]
enum Payment {
    Request,
    WithoutRequest,
    UnderAllowance,
    Period,
    PeriodAutomatically,
    PeriodUnderAllowance,
}

/// The first call of `payment` after the removal finds it, and the second is refused before it
/// runs. Both answer with the same [`PaymentResult`], and nothing is paid.
async fn payment_answers_removed(world: &World, payment: Payment) -> TestResult {
    let mut w = Box::pin(Wallets::open(world, true)).await?;
    let request = w.send_request("btc", false).await?;
    let recurring = w.send_request("btc", true).await?;
    let period = w.first()?;
    let allowance = w.allowance().await?.to_vec();
    match payment {
        Payment::Period | Payment::PeriodAutomatically => {
            w.subscribe(&recurring).await?;
        }
        Payment::PeriodUnderAllowance => {
            let accepted = w
                .payer
                .accept_subscription_under_allowance(recurring.clone(), allowance.clone())
                .await?;
            delivered(&w.payer, accepted.msg_id).await?;
        }
        Payment::WithoutRequest => {
            let list = vec![PrivateListEndpoint {
                identifier: "btc-lightning-bolt11".into(),
                payload: "lnbc1list".into(),
                single_use: false,
            }];
            let buyer = w.payer.identity().await?;
            w.seller.publish_list_to(buyer, list).await?;
            w.seller.flush().await?;
            Box::pin(receive(&w.payer)).await?;
        }
        Payment::Request | Payment::UnderAllowance => {}
    }
    let payee = w.seller.identity().await?;
    let id = fixed(w.app_id.clone(), "app id")?;
    let confirmed = UserConfirmed::shown_and_confirmed();
    Box::pin(w.signer.revoke(id, None, confirmed)).await?;

    for known in [false, true] {
        let removed = w.payer.lend(async |app| app.app_removed()).await?;
        assert_eq!(removed, known, "{payment:?}");
        let options = PaymentOptions::default();
        let (request, recurring) = (request.clone(), recurring.clone());
        let (period, allowance) = (period.clone(), allowance.clone());
        let payer = &w.payer;
        let told = match payment {
            Payment::Request => payer.pay_request(request, options).await,
            Payment::WithoutRequest => {
                let amount = crate::Amount {
                    asset: "btc".into(),
                    value: "1".into(),
                };
                payer
                    .pay_without_request(payee.clone(), amount, options)
                    .await
            }
            Payment::UnderAllowance => payer.pay_under_allowance(request, allowance, None).await,
            Payment::Period => payer.pay_period(recurring, period, options).await,
            Payment::PeriodAutomatically => {
                let price = PeriodPriceChoice::RequestedAmount;
                payer
                    .pay_period_automatically(recurring, period, price)
                    .await
            }
            Payment::PeriodUnderAllowance => {
                payer
                    .pay_period_under_allowance(recurring, period, None)
                    .await
            }
        };
        let told = told.map_err(|error| format!("{payment:?}, {known}: {error:?}"))?;
        let PaymentResult {
            decision: PaymentDecision::Error { error },
            public_failures,
        } = told
        else {
            return Err(format!("{payment:?}, {known}: not refused").into());
        };
        assert!(public_failures.is_empty(), "{payment:?}");
        assert_eq!(
            code::<()>(Err(error)).as_deref(),
            Some("app_removed"),
            "{payment:?}, {known}"
        );
        assert_eq!(w.account.calls.load(Ordering::SeqCst), 0, "{payment:?}");
        assert!(w.payer.payments().await?.is_empty(), "{payment:?}");
        // The Allowance the wallet holds still lists, from its store.
        let held = w.payer.allowances().await?;
        assert_eq!((held.entries.len(), held.left_out), (1, 0), "{payment:?}");
    }
    w.close().await
}

#[test]
fn test_removed_app_payments_answer_the_removal_as_their_result() {
    for payment in [
        Payment::Request,
        Payment::WithoutRequest,
        Payment::UnderAllowance,
        Payment::Period,
        Payment::PeriodAutomatically,
        Payment::PeriodUnderAllowance,
    ] {
        for backend in [Backend::Scripted, Backend::Service] {
            run(backend, async move |world: &World| {
                payment_answers_removed(world, payment).await
            });
        }
    }
}

async fn tidies_up(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let scopes = WalletScopes {
        pay: true,
        swap: true,
        ..Default::default()
    };
    let (_, wallet, id, mut signer) =
        Box::pin(enrolled_wallet(world, root.path(), account, scopes, None)).await?;
    Box::pin(receive(&wallet)).await?;
    let provider = world.identity("provider")?.public();
    let provider = pubky_id(&provider);
    let asked = wallet.swap_request_status(provider, QID.into()).await?;
    let id = fixed(id, "app id")?;
    Box::pin(signer.revoke(id, None, UserConfirmed::shown_and_confirmed())).await?;
    told(
        Box::pin(wallet.receive_and_look_up()).await,
        "needs_user",
        "app_removed",
    );

    // No resume records a payment's late answer any more, so none is tried again.
    let flights = wallet.rail().flights().clone();
    let settled = wallet
        .lend(async |app| settle(app, &flights, &id).await)
        .await?;
    assert!(settled);

    // The client is gone too and gives up no message. The request is let go all the same.
    let client =
        Box::pin(wallet.lend(async |app| app.app_mut().receive_and_look_up(None).await)).await??;
    assert!(client.stopped);
    assert_eq!(wallet.swap_held().await?.len(), 1);
    wallet.swap_release(asked.hash).await?;
    assert!(wallet.swap_held().await?.is_empty());
    wallet.shutdown().await?;
    Ok(())
}

/// The resume a late answer asks for makes a restored wallet's first read, which finds the
/// removal: the settle is over with it, and none is tried again.
async fn settle_finds_the_removal(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let wallet = Box::pin(enrolled_payer(world, root.path(), Arc::clone(&account)));
    let (_host, wallet, id, mut signer) = wallet.await?;
    Box::pin(receive(&wallet)).await?;
    let backup = wallet.backup().await?;
    wallet.shutdown().await?;
    let app_id = fixed(id.clone(), "app id")?;
    Box::pin(signer.revoke(app_id, None, UserConfirmed::shown_and_confirmed())).await?;

    let directory = tempfile::tempdir()?;
    let restored = Box::pin(host(world, directory.path(), account).restore(id, backup)).await?;
    let flights = restored.rail().flights().clone();
    let (known, settled) = restored
        .lend(async |app| (app.app_removed(), settle(app, &flights, &app_id).await))
        .await?;
    assert!(!known && settled);
    restored.shutdown().await?;
    Ok(())
}

#[test]
fn test_removed_app_settles_nothing_more_once_a_settle_finds_the_removal() {
    run(Backend::Scripted, settle_finds_the_removal);
}

#[test]
fn test_removed_app_settles_no_payment_and_releases_a_swap_request() {
    run(Backend::Scripted, tidies_up);
    run(Backend::Service, tidies_up);
}
