//! Ending an accepted Allowance beside a pending proposal this app can't read or trust (Paykit
//! spec 8.3, Ending): an end needs only the Allowance's own permanent record, and nothing more
//! is paid under it.

use paykit_lib::records::PendingAllowanceRecord;
use paykit_lib::Collection;
use paykit_sdk::{AllowanceRole, AllowanceStatus, AppScopes, PayOutcome, Paykit, Refusal};
use pubky_dispatch_client::app::{RecordContent, RecordTarget, Unopened, UserConfirmed};

use super::{first_grant_in, pays_under, terms};
use crate::common::{store, World};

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
    let accepted = paykit_lib::records::AllowanceRecord::read(
        held.content.value().unwrap(),
        &payer.identity(),
    )
    .unwrap();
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
