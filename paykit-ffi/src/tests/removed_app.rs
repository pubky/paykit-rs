//! An app the identity's signer removed, as a host sees it (Dispatch spec 12.2).

use super::{
    method::Account,
    periods::receive,
    refusal::categorized,
    statement::reopen_faulty,
    swap::QID,
    wallet::{enrolled_payer, enrolled_wallet, run},
};
use crate::{
    fixed, NativeWallet, PushPlatform, WalletError, WalletHost, WalletPushRelay, WalletScopes,
};
use pubky_dispatch_client::{
    app::{AppError, HomeserverReader, Refusal},
    store::Fault,
    transport::{BoxFuture, Request, Response, Transport, TransportError},
};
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
    ) -> BoxFuture<'_, Result<Option<Vec<u8>>, TransportError>> {
        if self.answers.load(Ordering::SeqCst) {
            return self.files.get(identity, path);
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
        Ok(host.load_app(env, id).await?)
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
    Box::pin(wallet.receive()).await?;

    // The signer removes the app, publishes that, and revokes the app's session with it. A
    // reader that needs the session hides the proof, however often the wallet reads, also
    // after a restart: the Dispatch's refusal is all it can tell.
    let id = fixed(id, "app id")?;
    Box::pin(signer.revoke(id, None, UserConfirmed::shown_and_confirmed())).await?;
    answers.store(false, Ordering::SeqCst);
    for _ in 0..2 {
        for _ in 0..3 {
            let read = Box::pin(wallet.receive()).await;
            told(read, "recovery", "dispatch_not_current");
        }
        wallet = restarted(&host, wallet, &answers).await?;
    }

    // The first receive after the host reads `/pub/` publicly tells the removal, and from then
    // on every call does, also after a restart with no Homeserver at all.
    answers.store(true, Ordering::SeqCst);
    told(
        Box::pin(wallet.receive()).await,
        "needs_user",
        "app_removed",
    );
    // It stays the answer once the client itself is gone, as after a read of its own.
    let client = Box::pin(wallet.lend(async |app| app.app_mut().receive(None).await)).await??;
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
            Box::pin(wallet.receive()).await,
            "needs_user",
            "app_removed",
        );
    }
    answers.store(false, Ordering::SeqCst);
    wallet = restarted(&host, wallet, &answers).await?;
    told(
        Box::pin(wallet.receive()).await,
        "needs_user",
        "app_removed",
    );
    let peer = world.identity("blocked-peer")?.public();
    told(wallet.block(peer.into()).await, "needs_user", "app_removed");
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
    Box::pin(wallet.receive()).await?;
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

/// The wallet's way out, which counts what it sends and can be cut.
struct Line {
    inner: Arc<dyn Transport>,
    sent: AtomicUsize,
    cut: AtomicBool,
}

impl Transport for Line {
    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        self.sent.fetch_add(1, Ordering::SeqCst);
        if self.cut.load(Ordering::SeqCst) {
            return Box::pin(async { Err(TransportError::Connect("cut".into())) });
        }
        self.inner.send(request)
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
        Ok(host.load_app(env, id).await?)
    });
    Ok(opened.await?)
}

/// The code `result` failed with, `None` where it didn't.
fn code<T>(result: Result<T, WalletError>) -> Option<String> {
    let (_, failure) = categorized(result.err()?)?;
    Some(failure.code())
}

/// Every call here needs the approval, and a removed app is refused it as removed.
async fn refuses_acting(wallet: &NativeWallet, peer: [u8; 32]) {
    let provider = pubky_dispatch_core::enc::pubky_id(&peer);
    let relay = || WalletPushRelay {
        origin: "https://relay.example".into(),
        platform: PushPlatform::Fcm,
    };
    macro_rules! refused {
        ($($call:ident($($given:expr),*),)+) => {$(
            let answer = code(Box::pin(wallet.$call($($given),*)).await);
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
        block(peer.into()),
        unblock(peer.into()),
        allow_list(),
        allow_connect(peer.into()),
        register_push(relay(), "https://relay.example/push".into(), "token".into()),
        reregister_push(relay()),
        rotate_push_key(relay()),
        unregister_push(),
        build_on_held_record(vec![0; 24]),
        resume_payments(),
        reconcile(),
        finish_reconciliation(),
        finish_swap_reconciliation(),
        end_confirmed_reconciliation(),
        end_swap_reconciliation(),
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
        payee_activity(),
        message_delivery("unknown".into()),
        notices(),
        allowances(),
        held_lists(),
        lists_waiting_for_endpoints(),
        publication_conflicts(),
        divergent_records(),
        blocked_counterparties(),
        admits(peer.into()),
        own_public_endpoints(),
        restore_state(),
        recovery_required(),
        unacknowledged_events(),
        swap_records(),
        backup(),
        identity(),
    ];
    assert!(wallet.swap_held().await.is_ok_and(|held| held.is_empty()));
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
        let sent = line.sent.load(Ordering::SeqCst);
        refuses_acting(&wallet, peer).await;
        reads_what_it_holds(&wallet, peer).await;
        assert_eq!(line.sent.load(Ordering::SeqCst), sent);
    }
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
    Box::pin(wallet.receive()).await?;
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
