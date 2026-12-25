//! Ending an accepted Allowance beside a pending proposal this app can't read or trust (Paykit
//! spec 8.3, Ending): an end needs only the Allowance's own permanent record, and nothing more
//! is paid under it.

use std::sync::Arc;

use paykit_lib::records::{AllowanceRecord, PendingAllowanceRecord};
use paykit_lib::Collection;
use paykit_sdk::{AllowanceRole, AllowanceStatus, AppScopes, PayOutcome, Paykit, Refusal};
use pubky_dispatch_client::app::{RecordContent, RecordTarget, Unopened, UserConfirmed};

use super::{first_grant_in, pays_under, terms};
use crate::common::{kept_keys, store, FailNextKeep, World};

/// The record of alice's pending proposal `id` with bob.
fn pending_target(world: &World, id: &paykit_lib::AllowanceId) -> RecordTarget {
    let family = Collection::AllowanceProposals;
    RecordTarget::new(
        pubky_dispatch_client::app::Collection::new(family.name(), family.fixed_policy()),
        &paykit_lib::derive::natural_key::allowance(&world.bob_id(), id),
    )
}

/// Another app of alice's that writes her Allowance records.
async fn phone(world: &World) -> Paykit {
    let scopes = AppScopes::new().allowance_execute().build().unwrap();
    Box::pin(world.join(&world.alice, "phone", scopes)).await
}

/// `payer` ends the Allowance at `key` after a payment under it: the end is recorded and
/// reaches the seller, and a later request isn't paid.
async fn ends(world: &World, payer: &mut Paykit, shop: &mut Paykit, key: &[u8; 32]) {
    Box::pin(payer.end_allowance(key)).await.unwrap();
    let ended = payer.allowance(key).await.unwrap();
    assert_eq!(ended.status, AllowanceStatus::Ended);
    let before = world.rail.all_executions();
    let more = Box::pin(pays_under(world, shop, payer, key, "1")).await;
    assert_eq!(
        more.outcome.unwrap_err().refusal(),
        Some(&Refusal::AllowanceEnded)
    );
    assert_eq!(world.rail.all_executions(), before);
    Box::pin(shop.receive(None)).await.unwrap();
    let theirs = shop.allowances().await.unwrap();
    let theirs = theirs.iter().find(|a| a.allowance_id == ended.allowance_id);
    assert_eq!(theirs.unwrap().status, AllowanceStatus::Ended);
}

/// A payment of 1 under the Allowance at `key`.
async fn pays_once(world: &World, payer: &mut Paykit, shop: &mut Paykit, key: &[u8; 32]) {
    world.rail.set_history_payer(payer.identity());
    let paid = Box::pin(pays_under(world, shop, payer, key, "1")).await;
    assert!(
        matches!(paid.outcome, Ok(PayOutcome::Paid { .. })),
        "{paid:?}"
    );
}

#[tokio::test]
async fn test_allowance_ends_beside_another_proposal_whose_record_diverged() {
    let storage = store();
    let (world, mut payer, mut shop, key) =
        Box::pin(first_grant_in(storage.clone(), terms())).await;
    Box::pin(pays_once(&world, &mut payer, &mut shop, &key)).await;
    let to = payer.identity();
    let other = Box::pin(shop.propose_allowance(to, AllowanceRole::Allowee, terms()))
        .await
        .unwrap();
    Box::pin(payer.receive(None)).await.unwrap();
    let pending = payer
        .app()
        .record_key(&pending_target(&world, &other.allowance_id))
        .unwrap();
    crate::divergent::set_divergent(&storage, &payer, &pending, true);
    let held = payer.app().shared_record(&pending).await.unwrap().unwrap();
    assert!(held.divergent && held.content.value().is_some());
    Box::pin(ends(&world, &mut payer, &mut shop, &key)).await;
}

#[tokio::test]
async fn test_allowance_ends_beside_another_proposal_under_a_key_not_held() {
    let (world, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    Box::pin(pays_once(&world, &mut payer, &mut shop, &key)).await;
    let mut phone = Box::pin(phone(&world)).await;
    // The phone proposes under a data epoch whose keys the wallet never gets.
    world.alice.next_doc(|doc| doc.data_epoch += 1).unwrap();
    let cert = phone.app().cert().clone();
    crate::unrequested::store_bundle(&world, phone.app_id(), &cert);
    for _ in 0..2 {
        Box::pin(phone.receive(None)).await.unwrap();
    }
    let to = world.bob_id();
    let other = Box::pin(phone.propose_executable_allowance(to, terms(), UserConfirmed::new()))
        .await
        .unwrap();
    world.alice.next_doc(|doc| doc.data_epoch += 1).unwrap();
    let newest = world.alice.dispatch().identity_doc().unwrap().data_epoch();
    let cert = payer.app().cert().clone();
    crate::unrequested::store_bundle_from(&world, payer.app_id(), &cert, newest);
    for _ in 0..2 {
        Box::pin(payer.receive(None)).await.unwrap();
    }
    let pending = pending_target(&world, &other.allowance_id);
    let pending = payer.app().record_key(&pending).unwrap();
    let held = payer.app().shared_record(&pending).await.unwrap().unwrap();
    assert!(matches!(
        held.content,
        RecordContent::Unreadable(Unopened::KeyNotHeld { .. })
    ));
    Box::pin(ends(&world, &mut payer, &mut shop, &key)).await;
}

#[tokio::test]
async fn test_allowance_ends_beside_its_own_proposal_written_again() {
    // Another own app writes the proposal back at its pending key after the acceptance
    // deleted it: the accepted Allowance still ends.
    let (world, mut payer, mut shop, key) = Box::pin(first_grant_in(store(), terms())).await;
    Box::pin(pays_once(&world, &mut payer, &mut shop, &key)).await;
    let held = payer.app().shared_record(&key).await.unwrap().unwrap();
    let accepted = AllowanceRecord::read(held.content.value().unwrap(), &payer.identity()).unwrap();
    let target = pending_target(&world, &accepted.allowance_id);
    let again = PendingAllowanceRecord::new(&payer.identity(), accepted.proposal).unwrap();
    let mut phone = Box::pin(phone(&world)).await;
    Box::pin(phone.receive(None)).await.unwrap();
    let again = again.to_json().unwrap();
    Box::pin(crate::periods::writes_value(&mut phone, &target, &again)).await;
    Box::pin(payer.receive(None)).await.unwrap();
    let pending = payer.app().record_key(&target).unwrap();
    let held = payer.app().shared_record(&pending).await.unwrap().unwrap();
    assert_eq!(held.content.value(), Some(again.as_slice()));
    Box::pin(ends(&world, &mut payer, &mut shop, &key)).await;
}

/// An earlier answer of the wallet's own to the proposal, signed and never sent.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Earlier {
    /// Alice's phone accepted the proposal instead, and is its executor.
    Acceptance,
    /// Bob accepted the proposal the wallet meant to withdraw, and the wallet is its executor.
    Withdrawal,
}

/// An accepted Allowance of alice's whose wallet still keeps `earlier`, and doesn't know the
/// proposal's record deleted: the wallet, bob's shop, alice's phone and the Allowance's key.
async fn beside_an_earlier_answer(
    world: &World,
    earlier: Earlier,
) -> (Paykit, Paykit, Paykit, [u8; 32]) {
    let storage = Arc::new(FailNextKeep::default());
    let scopes = || AppScopes::new().allowance_execute().build().unwrap();
    let config = Default::default();
    let mut payer =
        Box::pin(world.join_with(&world.alice, "wallet", scopes(), config, storage.clone())).await;
    let mut phone = Box::pin(phone(world)).await;
    let sells = AppScopes::new().allowance().request().build().unwrap();
    let mut shop = Box::pin(world.join(&world.bob, "shop", sells)).await;
    shop.app_mut().invite(&payer.identity()).await.unwrap();
    for own in [&mut payer, &mut phone] {
        own.app_mut().invite(&world.bob_id()).await.unwrap();
    }
    let to = world.bob_id();
    let key = if earlier == Earlier::Withdrawal {
        let sent = Box::pin(payer.propose_executable_allowance(to, terms(), UserConfirmed::new()))
            .await
            .unwrap();
        Box::pin(shop.receive(None)).await.unwrap();
        storage.fail_before_keep();
        assert!(Box::pin(payer.end_allowance(&sent.record)).await.is_err());
        let offer = shop
            .allowances()
            .await
            .unwrap()
            .entries
            .pop()
            .unwrap()
            .record;
        Box::pin(shop.accept_allowance(&offer)).await.unwrap();
        Box::pin(payer.receive(None)).await.unwrap();
        // Withdrawing took back the approval given with the proposal: the Allowance opened by
        // bob's acceptance is granted only once its user confirms it.
        let refused = Box::pin(payer.resume_allowance_executor(&sent.record))
            .await
            .unwrap_err();
        let Some(Refusal::AllowanceConfirmationNeeded { hold }) = refused.refusal() else {
            panic!("{refused}")
        };
        Box::pin(payer.confirm_allowance_executor(hold, UserConfirmed::new()))
            .await
            .unwrap();
        sent.record
    } else {
        let to = payer.identity();
        Box::pin(shop.propose_allowance(to, AllowanceRole::Allowee, terms()))
            .await
            .unwrap();
        for own in [&mut payer, &mut phone] {
            Box::pin(own.receive(None)).await.unwrap();
        }
        let key = payer
            .allowances()
            .await
            .unwrap()
            .entries
            .pop()
            .unwrap()
            .record;
        storage.fail_before_keep();
        let accepted = Box::pin(payer.accept_executable_allowance(&key, UserConfirmed::new()));
        assert!(accepted.await.is_err());
        Box::pin(phone.accept_executable_allowance(&key, UserConfirmed::new()))
            .await
            .unwrap();
        Box::pin(phone.resume_allowance_executor(&key))
            .await
            .unwrap();
        Box::pin(shop.receive(None)).await.unwrap();
        Box::pin(payer.receive(None)).await.unwrap();
        key
    };
    for deleted in kept_keys(&payer, "pce/").await {
        crate::local_state::delete(&mut payer, std::str::from_utf8(&deleted).unwrap()).await;
    }
    let kept = kept_keys(&payer, "ap/").await;
    assert_eq!(kept.len(), 1, "{earlier:?}: {kept:?}");
    (payer, shop, phone, key)
}

/// An earlier answer of the wallet's own to the proposal, never settled, holds no end: the end
/// is recorded and sent, no consent stays, and the executor is told (Paykit spec 8.3, Ending,
/// Ends reach the executor), also while a check over the proposal never settles.
async fn ends_beside_an_earlier_answer(earlier: Earlier, unresolved: bool) {
    let world = World::new();
    let (mut payer, mut shop, mut phone, key) =
        Box::pin(beside_an_earlier_answer(&world, earlier)).await;
    let view = payer.allowance(&key).await.unwrap();
    assert_eq!(view.status, AllowanceStatus::Accepted);
    assert_eq!(view.consented, earlier == Earlier::Withdrawal);
    if unresolved {
        let held = payer.app().shared_record(&key).await.unwrap().unwrap();
        let own = payer.identity();
        let held = AllowanceRecord::read(held.content.value().unwrap(), &own).unwrap();
        // Kept over what bob signed: his proposal, or his answer to the wallet's.
        let (record, theirs, version) = if earlier == Earlier::Acceptance {
            let target = pending_target(&world, &view.allowance_id);
            let pending = payer.app().record_key(&target).unwrap();
            let version = serde_json::json!({ "generation": 1, "version": 1 });
            (pending, held.proposal, Some(version))
        } else {
            (key, held.response.unwrap(), None)
        };
        Box::pin(crate::allowances::keep_evidence(
            &mut payer, &record, &theirs, version,
        ))
        .await;
    }
    Box::pin(ends(&world, &mut payer, &mut shop, &key)).await;
    assert!(!payer.allowance(&key).await.unwrap().consented);
    // The executor, told by the wallet's notice, or the wallet itself, pays no more.
    let told = Box::pin(phone.receive(None)).await.unwrap();
    assert_eq!(
        crate::allowances::received(&told, "paykit.executor_notice"),
        earlier == Earlier::Acceptance,
        "{told:?}"
    );
    let theirs = phone.allowance(&key).await.unwrap();
    assert_eq!(theirs.status, AllowanceStatus::Ended);
    assert!(!theirs.consented);
    // Whatever becomes of the earlier answer, the Allowance stays ended.
    for _ in 0..2 {
        Box::pin(payer.receive(None)).await.unwrap();
        Box::pin(shop.receive(None)).await.unwrap();
    }
    for (app, key) in [(&payer, key), (&shop, shop_key(&shop).await)] {
        let ended = app.allowance(&key).await.unwrap();
        assert_eq!(ended.status, AllowanceStatus::Ended, "{earlier:?}");
    }
}

#[tokio::test]
async fn test_allowance_ends_beside_its_own_earlier_acceptance() {
    Box::pin(ends_beside_an_earlier_answer(Earlier::Acceptance, false)).await;
}

#[tokio::test]
async fn test_allowance_ends_beside_its_own_earlier_acceptance_and_an_unresolved_proposal() {
    Box::pin(ends_beside_an_earlier_answer(Earlier::Acceptance, true)).await;
}

#[tokio::test]
async fn test_allowance_ends_beside_its_own_earlier_withdrawal() {
    Box::pin(ends_beside_an_earlier_answer(Earlier::Withdrawal, false)).await;
}

#[tokio::test]
async fn test_allowance_ends_beside_its_own_earlier_withdrawal_and_an_unresolved_answer() {
    Box::pin(ends_beside_an_earlier_answer(Earlier::Withdrawal, true)).await;
}

/// The key of the one Allowance `shop` holds.
async fn shop_key(shop: &Paykit) -> [u8; 32] {
    let held = shop.allowances().await.unwrap();
    assert_eq!(held.len(), 1);
    held[0].record
}
