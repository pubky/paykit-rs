//! An app the identity's signer removed, as a host sees it (Dispatch spec 12.2).

use super::{
    method::Account,
    refusal::categorized,
    wallet::{enrolled_payer, enrolled_wallet, run},
};
use crate::{fixed, NativeWallet, WalletError, WalletHost, WalletScopes};
use pubky_dispatch_client::{
    app::{AppError, HomeserverReader, Refusal},
    transport::{BoxFuture, TransportError},
};
use pubky_dispatch_harness::{Backend, World};
use pubky_dispatch_signer::UserConfirmed;
use std::{
    error::Error,
    sync::{
        atomic::{AtomicBool, Ordering},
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
fn told<T>(result: Result<T, WalletError>, case: &str, code: &str) {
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
