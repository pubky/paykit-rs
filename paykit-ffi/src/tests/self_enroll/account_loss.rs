//! Starting the account again after its Dispatch lost the account's data (Dispatch spec 12.6,
//! 12.8; Paykit spec 7.3).

use super::*;
use crate::{
    tests::reconcile, AccountLoss, AccountLossReason, PaymentDecision, PaymentOptions,
    PaymentOutcome, PaymentRefusal, ReconciliationFinish, RefusalKind, RequestId,
};
use paykit_lib::{
    Asset, Decimal, PaymentAmount, PaymentEndpointIdentifier, PaymentEndpointPayload,
    PaymentReference,
};
use paykit_sdk::{Paykit, RequestDestination, RequestDraft};
use std::collections::BTreeMap;

/// The generation a first enrollment gives.
const FIRST: u64 = 1;

fn loss(generation: u64) -> AccountLoss {
    AccountLoss {
        dispatch_origin: ORIGIN.into(),
        generation,
        reason: AccountLossReason::DataLost,
    }
}

impl Installation<'_> {
    async fn start_again(&self, saved: &[u8], lost: u64) -> Result<LocalSigner, WalletError> {
        self.host
            .start_account_again(
                self.id.key().secret_bytes().into(),
                saved.to_vec(),
                loss(lost),
            )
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
    let mut body = at_dispatch(world, id).await?.body().clone();
    body.record_max_age = Some(86_400);
    let another = IdentityDoc::sign(id.key(), body)?;
    let another = serde_json::to_vec(another.signed())?;
    publish(world, id, IDENTITY_PATH, &another).await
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
/// account starts at a later generation than any before, and each app connects again.
async fn with_the_key_alone(world: &World) -> TestResult {
    let [id] = identities(world, ["alone"]).await?;
    let (own, wallet, saved) = joined(world, &id).await?;
    wallet.shutdown().await?;
    drop(own);
    world.files().remove(id.public(), IDENTITY_PATH);
    publish(world, &id, SIGNER_BACKUP_PATH, b"{").await?;
    lose(world, &id, false).await?;

    let phone = Installation::new(world, &id)?;
    let first = phone.start_again(&saved, FIRST).await?;
    assert_ne!(first.signer_id, saved);
    assert!(first.cut_off.is_empty());
    let held = at_dispatch(world, &id).await?;
    assert!(held.generation() > 2 && held.body().apps.is_empty());
    started(world, &id, held.generation(), &first.signer_id).await?;
    assert_eq!(phone.start_again(&saved, FIRST).await?, first);
    assert_eq!(at_dispatch(world, &id).await?.hash(), held.hash());
    let wallet = phone.join(phone.ask(2).await?).await?;
    wallet.receive().await?;
    wallet.shutdown().await?;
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
                // The signer's backup, which this device writes before the delivery; a new
                // phone writes both files after it, the backup first.
                _ => world.files().fail_writes(1 + u32::from(new_phone), false),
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

/// A start that can't be finished never locks the user out: the call makes another one. A
/// single answer that doesn't verify, as an intermediary gives, still finishes the first; one
/// that stays while the Dispatch answers otherwise can mean that it changed its key. So does a
/// start an older copy of the device holds, once the generation it gave is lost too.
async fn past_a_start_that_cannot_end(world: &World) -> TestResult {
    let names = ["blip", "lasting", "older"];
    for (case, id) in names.into_iter().zip(identities(world, names).await?) {
        let (own, wallet, saved) = joined(world, &id).await?;
        wallet.shutdown().await?;
        lose(world, &id, false).await?;
        let refuse = || world.refuse("PUT", "/identity", 503, "unavailable");
        refuse();
        let stopped = own.start_again(&saved, FIRST).await;
        assert!(
            matches!(stopped, Err(WalletError::RetryLater { .. })),
            "{case}: {stopped:?}"
        );
        let (refusals, lost, given) = match case {
            "blip" => (1, FIRST, 2),
            "lasting" => (2, FIRST, 3),
            _ => (0, 2, 3),
        };
        for _ in 0..refusals {
            refuse();
        }
        let first = own.start_again(&saved, lost).await?;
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

/// The signer stopped on another `identity.json` before the loss, and still holds that alarm:
/// the tap clears it, so the new generation is published at once.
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

/// The Dispatch loses the account again before the wallet read the first start: that start is
/// lost too, so the call makes another one instead of answering that it is done. So it does
/// where the Dispatch lost all it knew of the account, and then answers that it doesn't host it.
async fn after_a_second_loss(world: &World) -> TestResult {
    let cases = [(false, false), (false, true), (true, false), (true, true)];
    let names = ["one", "two", "three", "four"];
    for ((all, new_phone), id) in cases.into_iter().zip(identities(world, names).await?) {
        let case = format!("all {all}, new phone {new_phone}");
        let (own, wallet, saved) = joined(world, &id).await?;
        lose(world, &id, false).await?;
        own.start_again(&saved, FIRST).await?;
        if all {
            Box::pin(world.lose_mark(ORIGIN, &id)).await?;
        }
        lose(world, &id, false).await?;
        let here = if new_phone {
            Installation::new(world, &id)?
        } else {
            own
        };
        let first = here.start_again(&saved, FIRST).await;
        let first = first.map_err(|error| format!("{case}: {error:?}"))?;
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
    for (secret, signer_id, loss, named) in [
        (vec![1; 31], vec![1; 16], loss(FIRST), "identity secret"),
        (secret(), vec![1; 15], loss(FIRST), "signer id"),
        (secret(), vec![1; 16], elsewhere, "dispatch origin"),
    ] {
        let refused = own.host.start_account_again(secret, signer_id, loss).await;
        assert!(
            matches!(&refused, Err(WalletError::InvalidInput { field }) if field == named),
            "{refused:?}"
        );
    }
    world.close().await?;
    Ok(())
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
    own.host.start_account_again(secret, saved, told).await?;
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
