//! A host's own statements signed with the app key (Dispatch spec 13.2).

use super::{
    method::Account,
    payee::invalid,
    refusal::categorized,
    wallet::{enrolled_payer, run},
};
use crate::{fixed, NativeWallet, StorageError, WalletError, WalletHost};
use pubky_dispatch_client::{
    app::AppError,
    store::{Fault, FaultStore, StoreHandle},
    StoreError,
};
use pubky_dispatch_core::{
    enc::{hash, split_lp},
    records::AppCert,
    sig::{signed_bytes, verify, SignedDoc},
};
use pubky_dispatch_harness::{Backend, World};
use pubky_dispatch_signer::{CertChange, UserConfirmed};
use std::{
    error::Error,
    sync::{Arc, Mutex},
};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

const LABEL: &str = "example/v1/link";

/// Labels the protocols of these bindings sign under, or could in a later version.
const RESERVED: [&str; 9] = [
    "pubky-dispatch/",
    pubky_dispatch_core::labels::sig::HTTP,
    "pubky-dispatch/v2/app-record",
    "paykit/",
    paykit_lib::grant::EXECUTOR_GRANT_LABEL,
    paykit_lib::grant::LEDGER_HANDOFF_LABEL,
    paykit_lib::recovery::RECOVERY_UPLOAD_LABEL,
    "paykit/v2/link",
    swap_protocol::frame::FRAME_LABEL,
];

/// Three binary fields with zero bytes at their ends and inside.
fn fields() -> Vec<Vec<u8>> {
    let mut last = vec![0; 84];
    last[40] = 255;
    vec![[[0u8, 7]; 16].concat(), vec![0; 32], last]
}

fn refused_as<T>(result: Result<T, WalletError>, code: &str) -> TestResult {
    let (case, failure) = result
        .err()
        .and_then(categorized)
        .ok_or("expected a categorized wallet refusal")?;
    assert_eq!((case, failure.code().as_str()), ("recovery", code));
    Ok(())
}

/// Split a certificate's signed document bytes into its body and signature.
fn split(certificate: &[u8]) -> TestResult<SignedDoc> {
    let parts = split_lp(certificate).ok_or("the certificate doesn't split")?;
    let [body, sig] = parts.as_slice() else {
        return Err("the certificate isn't a body and a signature".into());
    };
    Ok(SignedDoc::from_parts(
        body,
        &fixed(sig.clone(), "signature")?,
    ))
}

async fn verifies(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (_, wallet, id, _) = Box::pin(enrolled_payer(world, root.path(), account)).await?;
    let signed = wallet.sign_statement(LABEL.into(), fields()).await?;

    // What a verifier does: split the certificate, verify it under the identity it expects,
    // find the hash of its bytes in `identity.json`, then verify the signature with the key
    // the certificate names.
    let identity = world.identity("buyer")?.public();
    let document = split(&signed.certificate)?;
    let certificate = AppCert::verify(&document, &identity)?;
    assert_eq!(certificate.body().app_id.as_slice(), id);
    wallet
        .lend(async |app| {
            assert_eq!(&document, app.app().cert().signed());
            assert!(app
                .app()
                .own_identity()
                .body()
                .apps
                .iter()
                .any(|listed| listed.app_id.as_slice() == id
                    && listed.cert == hash(&signed.certificate)));
        })
        .await?;
    let stranger = world.identity("stranger")?.public();
    assert!(AppCert::verify(&document, &stranger).is_err());

    let owned = fields();
    let given: Vec<&[u8]> = owned.iter().map(Vec::as_slice).collect();
    let mut input = Vec::new();
    for part in std::iter::once(LABEL.as_bytes()).chain(given.iter().copied()) {
        input.extend_from_slice(&u32::try_from(part.len())?.to_be_bytes());
        input.extend_from_slice(part);
    }
    assert_eq!(input, signed_bytes(LABEL, &given));
    let key = certificate.body().signing_key;
    let signature = fixed(signed.signature, "signature")?;
    verify(&key, LABEL, &given, &signature)?;

    // The same bytes split into other fields, or under another label, don't verify.
    let joined = owned.concat();
    let moved = [&joined[..31], &joined[31..64], &joined[64..]];
    assert!(verify(&key, LABEL, &moved, &signature).is_err());
    assert!(verify(&key, LABEL, &given[..2], &signature).is_err());
    assert!(verify(&key, "example/v1/other", &given, &signature).is_err());
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_sign_statement_verifies_with_the_certified_key() {
    run(Backend::Scripted, verifies);
    run(Backend::Service, verifies);
}

async fn refuses_input(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (_, wallet, _, _) = Box::pin(enrolled_payer(world, root.path(), account)).await?;
    for label in RESERVED.into_iter().chain([""]) {
        invalid(wallet.sign_statement(label.into(), fields()).await, "label");
    }
    // Only the name before the first `/` is taken, not every label that starts like it.
    for label in ["paykit-example/v1/link", "swaps/v1/link"] {
        wallet.sign_statement(label.into(), fields()).await?;
    }
    // The bound counts the label, the fields and every length before them.
    let room = 16 * 1024 - (4 + LABEL.len()) - 4;
    wallet
        .sign_statement(LABEL.into(), vec![vec![1; room]])
        .await?;
    for over in [
        vec![vec![1; room + 1]],
        vec![vec![1; room], Vec::new()],
        vec![Vec::new(); 4096],
    ] {
        invalid(wallet.sign_statement(LABEL.into(), over).await, "fields");
    }
    // A label with no room left for itself is the label's fault, whatever the fields.
    let longest = "x".repeat(16 * 1024 - 4);
    wallet.sign_statement(longest.clone(), Vec::new()).await?;
    invalid(
        wallet.sign_statement(longest.clone(), vec![vec![]]).await,
        "fields",
    );
    for given in [Vec::new(), fields()] {
        invalid(
            wallet.sign_statement(format!("{longest}x"), given).await,
            "label",
        );
    }
    wallet.shutdown().await?;
    // A closed wallet refuses the same input the same way.
    for label in RESERVED.into_iter().chain([""]) {
        invalid(wallet.sign_statement(label.into(), fields()).await, "label");
    }
    assert!(matches!(
        wallet.sign_statement(LABEL.into(), fields()).await,
        Err(WalletError::Closed)
    ));
    Ok(())
}

#[test]
fn test_sign_statement_refuses_reserved_labels_and_oversized_input() {
    run(Backend::Scripted, refuses_input);
}

async fn removed(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (_, wallet, id, mut signer) = Box::pin(enrolled_payer(world, root.path(), account)).await?;
    wallet.sign_statement(LABEL.into(), fields()).await?;
    let id: [u8; 16] = fixed(id, "app id")?;
    Box::pin(signer.revoke(id, None, UserConfirmed::shown_and_confirmed())).await?;
    // The read that learns of the removal can fail as `not_current`: it keeps the
    // `identity.json` that removes the app, then its fetch of that version's keys is refused.
    // The next one stops on the document kept.
    let mut stopped = false;
    for _ in 0..8 {
        match Box::pin(wallet.receive()).await {
            Ok(report) => stopped = report.stopped,
            refused => refused_as(refused, "dispatch_not_current")?,
        }
        if stopped {
            break;
        }
    }
    assert!(stopped, "the removed wallet did not stop");
    refused_as(wallet.sign_statement(LABEL.into(), fields()).await, "gone")?;
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_sign_statement_refuses_in_a_removed_app() {
    run(Backend::Scripted, removed);
    run(Backend::Service, removed);
}

async fn stopped(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (_, wallet, _, _) = Box::pin(enrolled_payer(world, root.path(), account)).await?;
    wallet.sign_statement(LABEL.into(), fields()).await?;
    wallet
        .lend(async |app| {
            app.app_mut()
                .raise_rollback("paykit", "test rollback")
                .await
        })
        .await??;
    refused_as(
        wallet.sign_statement(LABEL.into(), fields()).await,
        "stopped",
    )?;
    for label in RESERVED {
        invalid(wallet.sign_statement(label.into(), fields()).await, "label");
    }
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_sign_statement_refuses_in_a_stopped_app() {
    run(Backend::Scripted, stopped);
}

/// Reopen `wallet` over a store that applies a commit and then answers that its outcome is
/// unknown.
async fn reopen_faulty(
    host: &WalletHost,
    wallet: Arc<NativeWallet>,
    fault: Fault,
) -> TestResult<(Arc<NativeWallet>, Arc<FaultStore>)> {
    let id = fixed(wallet.app_id().await?, "app id")?;
    wallet.shutdown().await?;
    let slot = Mutex::new(None);
    let wallet = host
        .open_wallet(id, async |mut env| {
            let store = Arc::new(FaultStore::new(env.store.store().clone(), fault));
            *slot.lock().unwrap() = Some(Arc::clone(&store));
            env.store = StoreHandle::new(store);
            Ok(host.load_app(env, id).await?)
        })
        .await?;
    let store = slot.lock().unwrap().take().ok_or("no store was opened")?;
    Ok((wallet, store))
}

/// Receive until the commit that `store` answers as unknown.
async fn receive_until_unknown(wallet: &NativeWallet) -> TestResult {
    for _ in 0..8 {
        match Box::pin(wallet.receive()).await {
            Ok(report) => assert!(!report.stopped, "the commit was not answered as unknown"),
            Err(WalletError::Storage {
                failure: StorageError::Unknown,
            }) => return Ok(()),
            refused => refused_as(refused, "dispatch_not_current")?,
        }
    }
    Err("no commit was answered as unknown".into())
}

async fn unknown_alarm(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (host, wallet, _, _) = Box::pin(enrolled_payer(world, root.path(), account)).await?;
    let (wallet, _) = reopen_faulty(&host, wallet, Fault::FailAfter(1)).await?;
    let raised = wallet
        .lend(async |app| {
            app.app_mut()
                .raise_rollback("paykit", "test rollback")
                .await
        })
        .await?;
    assert!(matches!(raised, Err(AppError::Store(StoreError::Unknown))));
    refused_as(
        wallet.sign_statement(LABEL.into(), fields()).await,
        "stopped",
    )?;
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_sign_statement_refuses_after_an_alarm_with_an_unknown_commit() {
    run(Backend::Scripted, unknown_alarm);
    run(Backend::Service, unknown_alarm);
}

async fn unknown_removal(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (host, wallet, id, mut signer) =
        Box::pin(enrolled_payer(world, root.path(), account)).await?;
    let (wallet, store) = reopen_faulty(&host, wallet, Fault::None).await?;
    let id: [u8; 16] = fixed(id, "app id")?;
    Box::pin(signer.revoke(id, None, UserConfirmed::shown_and_confirmed())).await?;
    // The commit that keeps the removal.
    store.apply_put_once_as_unknown(b"gone");
    drop(store);
    receive_until_unknown(&wallet).await?;
    refused_as(wallet.sign_statement(LABEL.into(), fields()).await, "gone")?;
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_sign_statement_refuses_after_a_removal_with_an_unknown_commit() {
    run(Backend::Scripted, unknown_removal);
    run(Backend::Service, unknown_removal);
}

async fn unknown_renewal(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (host, wallet, id, mut signer) =
        Box::pin(enrolled_payer(world, root.path(), account)).await?;
    let (wallet, store) = reopen_faulty(&host, wallet, Fault::None).await?;
    let id: [u8; 16] = fixed(id, "app id")?;
    let expiry = world
        .now_ms()
        .checked_add(3_600_000)
        .ok_or("certificate expiry overflow")?;
    let change = CertChange {
        expires_at: Some(expiry),
        ..Default::default()
    };
    Box::pin(signer.renew(id, change)).await?;
    // The commit that takes the renewed certificate also keeps the record signed under it.
    store.apply_put_once_as_unknown(b"record");
    drop(store);
    receive_until_unknown(&wallet).await?;
    let held = wallet
        .lend(async |app| app.app().cert().expires_at())
        .await?;
    assert_ne!(held, expiry, "the open wallet already holds the renewal");

    let signed = wallet.sign_statement(LABEL.into(), fields()).await?;
    let document = split(&signed.certificate)?;
    let certificate = AppCert::verify(&document, &world.identity("buyer")?.public())?;
    assert_eq!(certificate.expires_at(), expiry);
    let owned = fields();
    let given: Vec<&[u8]> = owned.iter().map(Vec::as_slice).collect();
    verify(
        &certificate.body().signing_key,
        LABEL,
        &given,
        &fixed(signed.signature, "signature")?,
    )?;
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_sign_statement_carries_a_renewal_with_an_unknown_commit() {
    run(Backend::Scripted, unknown_renewal);
    run(Backend::Service, unknown_renewal);
}
