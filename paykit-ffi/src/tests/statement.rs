//! A host's own statements signed with the app key (Dispatch spec 13.2).

use super::{
    method::Account,
    payee::invalid,
    refusal::categorized,
    wallet::{enrolled_payer, run},
};
use crate::{fixed, WalletError};
use pubky_dispatch_core::{
    enc::{hash, split_lp},
    records::AppCert,
    sig::{signed_bytes, verify, SignedDoc},
};
use pubky_dispatch_harness::{Backend, World};
use std::{error::Error, sync::Arc};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

const LABEL: &str = "example/v1/link";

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

async fn verifies(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (_, wallet, id, _) = Box::pin(enrolled_payer(world, root.path(), account)).await?;
    let signed = wallet.sign_statement(LABEL.into(), fields()).await?;

    // What a verifier does: split the certificate, verify it under the identity it expects,
    // find the hash of its bytes in `identity.json`, then verify the signature with the key
    // the certificate names.
    let identity = world.identity("buyer")?.public();
    let parts = split_lp(&signed.certificate).ok_or("the certificate doesn't split")?;
    let [body, sig] = parts.as_slice() else {
        return Err("the certificate isn't a body and a signature".into());
    };
    let document = SignedDoc::from_parts(body, &fixed(sig.clone(), "signature")?);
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
    for label in [
        "",
        "pubky-dispatch/",
        pubky_dispatch_core::labels::sig::HTTP,
        "pubky-dispatch/v2/app-record",
        "paykit/",
        paykit_lib::grant::EXECUTOR_GRANT_LABEL,
        paykit_lib::grant::LEDGER_HANDOFF_LABEL,
        paykit_lib::recovery::RECOVERY_UPLOAD_LABEL,
        "paykit/v2/link",
        swap_protocol::frame::FRAME_LABEL,
    ] {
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
    wallet.shutdown().await?;
    invalid(
        wallet.sign_statement(String::new(), fields()).await,
        "label",
    );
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
    Box::pin(signer.revoke(
        id,
        None,
        pubky_dispatch_signer::UserConfirmed::shown_and_confirmed(),
    ))
    .await?;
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
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_sign_statement_refuses_in_a_stopped_app() {
    run(Backend::Scripted, stopped);
}
