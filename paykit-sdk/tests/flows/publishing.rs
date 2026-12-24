//! A merchant updates the reusable endpoint it shares with a chosen contact.

use crate::common::{btc, endpoint, receive_and_send, World};
use paykit_lib::bodies::ListEndpoint;
use paykit_lib::derive::natural_key;
use paykit_lib::records::ListPublicationRecord;
use paykit_lib::PaymentEndpointPayload;
use paykit_sdk::{PayOutcome, Paykit, UnrequestedPayment};
use pubky_dispatch_client::app::{
    Collection, KeptReason, RecordApplication, RecordRead, RecordTarget,
};
use pubky_dispatch_core::ident::Policy;

pub(super) fn target(shop: &Paykit, recipient: &[u8; 32], generation: u64) -> RecordTarget {
    let policy = Policy::new("paykit_request", &["paykit_request"]).permanent(Some(generation));
    RecordTarget::new(
        Collection::new("paykit.private_list_publications", policy),
        &natural_key::list_publication(&shop.app_id(), recipient, generation),
    )
}

/// The endpoints of a Private Payment List, as a host sets them.
pub(crate) type Endpoints =
    std::collections::BTreeMap<paykit_lib::PaymentEndpointIdentifier, ListEndpoint>;

pub(crate) fn offered(offer: &str) -> Endpoints {
    [(endpoint("btc-lightning-bolt12"), reusable(offer))]
        .into_iter()
        .collect()
}

pub(crate) fn reusable(payload: &str) -> ListEndpoint {
    ListEndpoint {
        payload: PaymentEndpointPayload::new(payload).unwrap(),
        single_use: false,
    }
}

#[tokio::test]
async fn test_publication_updates_one_contacts_payable_list() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    let generation = shop.app().own_identity().generation();
    let target = target(&shop, &w.alice_id(), generation);
    let key = shop.app().record_key(&target).unwrap();
    for (counter, offer) in [(1, "lno1first"), (2, "lno1second")] {
        let previous = shop.app_mut().read_record_fresh(&target).await.unwrap();
        if counter == 1 {
            assert!(matches!(
                previous,
                RecordRead::Kept {
                    record: None,
                    reason: KeptReason::NotFound
                }
            ));
        } else {
            let RecordRead::Fresh(record) = previous else {
                panic!("counter not current: {previous:?}")
            };
            let before = ListPublicationRecord::read(record.content.value().unwrap()).unwrap();
            assert_eq!(record.policy, target.collection.policy);
            assert_eq!(before.counter, counter - 1);
        }
        shop.publish_list_to(w.alice_id(), offered(offer))
            .await
            .unwrap();
        wallet.receive(None).await.unwrap();
        let result = wallet
            .pay_without_request(UnrequestedPayment::new(w.bob_id(), btc("0.001")))
            .await
            .outcome
            .unwrap();
        assert!(matches!(result, PayOutcome::Paid { .. }), "{result:?}");
        assert_eq!(
            w.rail.selections().last().unwrap().0[0].payload.as_str(),
            offer
        );
        assert_eq!(
            w.record_writes(&w.bob, &key),
            usize::try_from(counter).unwrap()
        );
    }
}

#[tokio::test]
async fn test_publication_restored_withdrawal_never_admits_its_recipient() {
    use crate::common::store;
    use paykit_sdk::PaykitConfig;
    use pubky_dispatch_client::app::Delivery;

    let w = World::new();
    let mut shop = w
        .join(
            &w.bob,
            "shop",
            paykit_sdk::AppScopes::new()
                .request()
                .manage_contacts()
                .build()
                .unwrap(),
        )
        .await;
    let mut wallet = w
        .join(
            &w.alice,
            "wallet",
            paykit_sdk::AppScopes::new().pay().build().unwrap(),
        )
        .await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    let recipient = w.alice_id();
    let backup = shop.backup().await.unwrap();
    shop.publish_list_to(recipient, offered("lno1first"))
        .await
        .unwrap();
    let target = target(&shop, &recipient, 1);
    let key = shop.app().record_key(&target).unwrap();
    let held = shop.app().shared_record(&key).await.unwrap().unwrap();
    let first = ListPublicationRecord::read(held.content.value().unwrap()).unwrap();
    assert!(matches!(
        shop.app().delivery(&first.msg_id).await.unwrap(),
        Some(Delivery::Accepted { .. })
    ));
    let admitted = shop.app_mut().allow_list().await.unwrap().peers;
    assert!(admitted
        .iter()
        .any(|entry| entry.pubky == recipient && entry.reply.is_some()));
    shop.app_mut().remove_reply(&recipient).await.unwrap();
    drop(shop);
    // The restored shop can't reach the recipient yet.
    let path = pubky_dispatch_core::records::IDENTITY_PATH;
    let document = w.homeserver.file(recipient, path).unwrap();
    w.homeserver.remove(recipient, path);

    let mut shop = Paykit::restore(
        w.env(&w.bob, store()),
        PaykitConfig::default(),
        &backup,
        w.rail.clone(),
        w.timer(),
    )
    .await
    .unwrap();
    shop.receive(None).await.unwrap();
    let held = shop.app().shared_record(&key).await.unwrap().unwrap();
    let withdrawal = ListPublicationRecord::read(held.content.value().unwrap()).unwrap();
    assert_eq!(withdrawal.counter, first.counter + 1);
    assert!(matches!(
        shop.app().delivery(&withdrawal.msg_id).await.unwrap(),
        Some(Delivery::Queued { .. })
    ));
    assert!(shop
        .app_mut()
        .allow_list()
        .await
        .unwrap()
        .peers
        .iter()
        .all(|entry| entry.reply.is_none()));
    w.homeserver.put(recipient, path, document);
    let retry = shop
        .app_mut()
        .flush_message(&withdrawal.msg_id)
        .await
        .unwrap();
    assert!(
        matches!(retry, Some(Delivery::Accepted { .. })),
        "{retry:?}"
    );
    assert!(shop
        .app_mut()
        .allow_list()
        .await
        .unwrap()
        .peers
        .iter()
        .all(|entry| entry.reply.is_none()));
}

#[tokio::test]
async fn test_publication_restore_lists_former_and_current_recipients() {
    use crate::common::{store, BOB_ORIGIN};
    use paykit_sdk::PaykitConfig;
    use pubky_dispatch_core::records::Inbox;
    let w = World::new();
    let mut shop = w.shop().await;
    let mut wallet = w.wallet("wallet").await;
    let mut other = w
        .join(
            &w.carol,
            "other",
            paykit_sdk::AppScopes::new().pay().build().unwrap(),
        )
        .await;
    other.app_mut().invite(&w.bob_id()).await.unwrap();
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    let backup = shop.backup().await.unwrap();
    shop.publish_list_to(w.alice_id(), offered("lno1former"))
        .await
        .unwrap();
    wallet.receive(None).await.unwrap();
    let paid = wallet
        .pay_without_request(UnrequestedPayment::new(w.bob_id(), btc("0.001")))
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    let former = target(&shop, &w.alice_id(), 1);
    let former_key = shop.app().record_key(&former).unwrap();
    let changed = w.bob.dispatch().change_key_into([74; 32]);
    w.router.add_dispatch(BOB_ORIGIN, &changed);
    let current = w
        .bob
        .sign_next(|body| {
            body.generation = 2;
            body.inbox = Inbox::new(BOB_ORIGIN, changed.service_key());
        })
        .unwrap();
    changed.deliver_identity(&current).unwrap();
    shop.app_mut().refresh_identity().await.unwrap();
    shop.app_mut().follow_provider().await.unwrap();
    let carol = w.carol.identity().public();
    shop.publish_list_to(carol, offered("lno1former"))
        .await
        .unwrap();
    let current = target(&shop, &carol, 2);
    let current_key = shop.app().record_key(&current).unwrap();
    assert!(changed.record(&former_key).is_some());
    assert!(changed.record(&current_key).is_some());
    drop(shop);

    let mut restored = Paykit::restore(
        w.env(&w.bob, store()),
        PaykitConfig::default(),
        &backup,
        w.rail.clone(),
        w.timer(),
    )
    .await
    .unwrap();
    restored.app_mut().refresh_identity().await.unwrap();
    restored.app_mut().follow_provider().await.unwrap();
    assert_eq!(restored.app().own_identity().generation(), 2);
    assert!(restored
        .app()
        .shared_record(&former_key)
        .await
        .unwrap()
        .is_none());
    let page = restored
        .app_mut()
        .list_collection(&current.collection)
        .await
        .unwrap();
    assert_eq!(page.records, 2, "{page:?}");
    assert!(!page.more);
    let known = restored
        .app()
        .records_of("paykit.private_list_publications")
        .await
        .unwrap();
    assert!(
        known
            .iter()
            .any(|r| r.key == current_key && r.policy == current.collection.policy),
        "{known:?}"
    );
    assert!(!known.iter().any(|r| r.key == former_key));
    let withdrawal = target(&restored, &w.alice_id(), 2);
    let withdrawal_key = restored.app().record_key(&withdrawal).unwrap();
    assert!(changed.record(&withdrawal_key).is_none());
    receive_and_send(&mut restored).await;
    let known = restored
        .app()
        .records_of("paykit.private_list_publications")
        .await
        .unwrap();
    assert!(
        known
            .iter()
            .any(|r| r.key == former_key && r.policy == former.collection.policy),
        "{known:?}"
    );
    let RecordRead::Fresh(latest) = restored
        .app_mut()
        .read_record_fresh(&withdrawal)
        .await
        .unwrap()
    else {
        panic!("no current withdrawal");
    };
    let withdrawn = ListPublicationRecord::read(latest.content.value().unwrap()).unwrap();
    assert_eq!((withdrawn.generation, withdrawn.counter), (2, 1));
    assert_eq!(withdrawn.recipient, w.alice_id());
    let sent = restored
        .app()
        .sent_to(&w.alice_id(), 0, u64::MAX)
        .await
        .unwrap();
    let sent = sent.iter().find(|m| m.msg_id == withdrawn.msg_id).unwrap();
    assert_eq!(sent.plaintext.hash(), withdrawn.message_hash);
    let signed = pubky_dispatch_core::message::Message::parse(
        sent.plaintext.json(),
        paykit_lib::kinds::OPAQUE_MEMBERS,
    )
    .unwrap();
    let list = paykit_lib::bodies::PrivatePaymentList::from_body(&signed.body).unwrap();
    assert_eq!(list.version, paykit_lib::ListVersion::new(2, 1).unwrap());
    assert!(list.payment_endpoints.is_empty());
    wallet.receive(None).await.unwrap();
    let stopped = wallet
        .pay_without_request(UnrequestedPayment::new(w.bob_id(), btc("0.001")))
        .await
        .outcome;
    assert!(
        matches!(
            stopped.as_ref().err().and_then(|e| e.refusal()),
            Some(paykit_sdk::Refusal::WaitingForList { .. })
        ),
        "{stopped:?}"
    );
    assert_eq!(w.rail.all_executions().len(), 1);
    let again = restored.backup().await.unwrap();
    drop(restored);
    let mut restored = Paykit::restore(
        w.env(&w.bob, store()),
        PaykitConfig::default(),
        &again,
        w.rail.clone(),
        w.timer(),
    )
    .await
    .unwrap();
    receive_and_send(&mut restored).await;
    let read = restored
        .app_mut()
        .read_record_fresh(&withdrawal)
        .await
        .unwrap();
    let RecordRead::Fresh(second) = read else {
        panic!("no second withdrawal: {read:?}");
    };
    let second = ListPublicationRecord::read(second.content.value().unwrap()).unwrap();
    assert_eq!((second.generation, second.counter), (2, 2));
    assert_ne!(second.msg_id, withdrawn.msg_id);
}

#[tokio::test]
async fn test_publication_lost_first_race_reads_the_winning_counter() {
    use crate::common::{store, ReadHook};
    use paykit_sdk::{AppScopes, PaykitConfig};
    use pubky_dispatch_core::http::ErrorCode;
    use std::sync::Arc;
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let hook = Arc::new(ReadHook::new(w.router.clone()));
    let mut shop = w
        .join_through(
            &w.bob,
            "publisher",
            AppScopes::new().request().build().unwrap(),
            PaykitConfig::default(),
            store(),
            hook.clone(),
        )
        .await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    let backup = shop.backup().await.unwrap();
    let mut other = Paykit::restore(
        w.env(&w.bob, store()),
        PaykitConfig::default(),
        &backup,
        w.rail.clone(),
        w.timer(),
    )
    .await
    .unwrap();
    other.receive(None).await.unwrap();
    let recipient = w.alice_id();
    let target = target(&shop, &recipient, 1);
    let key = shop.app().record_key(&target).unwrap();
    hook.after_read(
        &format!("records/{}", pubky_dispatch_core::enc::b64(&key)),
        move || {
            std::thread::spawn(move || {
                tokio::runtime::Builder::new_current_thread()
                    .build()
                    .unwrap()
                    .block_on(other.publish_list_to(recipient, offered("lno1winning")))
                    .unwrap();
            })
            .join()
            .unwrap();
        },
    );
    let lost = shop
        .publish_list_to(recipient, offered("lno1new"))
        .await
        .unwrap_err();
    assert!(hook.fired());
    assert_eq!(lost.code(), Some(ErrorCode::Conflict), "{lost}");
    assert!(lost.kept_batch().is_none());
    assert_eq!(w.record_writes(&w.bob, &key), 1);
    shop.publish_list_to(recipient, offered("lno1new"))
        .await
        .unwrap();
    assert_eq!(w.record_writes(&w.bob, &key), 2);
    wallet.receive(None).await.unwrap();
    let result = wallet
        .pay_without_request(UnrequestedPayment::new(w.bob_id(), btc("0.001")))
        .await
        .outcome
        .unwrap();
    assert!(matches!(result, PayOutcome::Paid { .. }), "{result:?}");
    assert_eq!(
        w.rail.selections().last().unwrap().0[0].payload.as_str(),
        "lno1new"
    );
}

#[tokio::test]
async fn test_publication_lost_answer_settles_the_original_before_replacing_its_list() {
    use crate::common::store;
    use paykit_sdk::{AppScopes, PaykitConfig, Refusal};
    use pubky_dispatch_client::app::{Delivery, KeptBatchStatus};
    use pubky_dispatch_client::testing::Fault;

    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let storage = store();
    let mut shop = w
        .join_with(
            &w.bob,
            "publisher",
            AppScopes::new().request().build().unwrap(),
            PaykitConfig::default(),
            storage.clone(),
        )
        .await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    let id = shop.app_id();
    let target = target(&shop, &w.alice_id(), 1);
    let key = shop.app().record_key(&target).unwrap();
    w.bob.dispatch().fail_next(Fault::LoseAnswer {
        path: "/ops".into(),
    });
    let first = shop
        .publish_list_to(w.alice_id(), offered("lno1original"))
        .await
        .unwrap_err();
    let batch = first.kept_batch().unwrap();
    assert_eq!(w.record_writes(&w.bob, &key), 1);
    let owed = shop.app().queued_messages("paykit").await.unwrap();
    let original = owed
        .iter()
        .find(|m| m.kept_batch == Some(batch))
        .unwrap()
        .msg_id
        .clone();
    assert!(
        matches!(shop.app().delivery(&original).await.unwrap(), Some(Delivery::Kept {batch_id}) if batch_id == batch)
    );
    drop(shop);
    let mut shop = w.load_on_clock(&w.bob, storage, id, w.clock.clone()).await;
    let still_owed = shop
        .publish_list_to(w.alice_id(), offered("lno1original"))
        .await
        .unwrap_err();
    assert!(
        matches!(still_owed.refusal(), Some(Refusal::NotNow(_))),
        "{still_owed}"
    );
    assert_eq!(w.record_writes(&w.bob, &key), 1);
    // The change is kept while the original's batch is unresolved.
    let waiting = shop
        .publish_list_to(w.alice_id(), offered("lno1changed"))
        .await
        .unwrap_err();
    assert!(
        matches!(waiting.refusal(), Some(Refusal::NotNow(_))),
        "{waiting}"
    );
    assert!(matches!(
        shop.app().kept_batch(batch).await.unwrap(),
        Some(KeptBatchStatus::Kept { .. })
    ));
    shop.app_mut().receive_and_look_up(None).await.unwrap();
    assert!(matches!(
        shop.app().kept_batch(batch).await.unwrap(),
        Some(KeptBatchStatus::Applied { .. })
    ));
    shop.flush().await.unwrap();
    let original_view = shop.app().queued_messages("paykit").await.unwrap();
    assert!(
        original_view
            .iter()
            .any(|m| m.msg_id == original && !m.may_send),
        "{original_view:?}"
    );
    shop.publish_list_to(w.alice_id(), offered("lno1changed"))
        .await
        .unwrap();
    assert_eq!(w.record_writes(&w.bob, &key), 2);
    wallet.receive(None).await.unwrap();
    let result = wallet
        .pay_without_request(UnrequestedPayment::new(w.bob_id(), btc("0.001")))
        .await
        .outcome
        .unwrap();
    assert!(matches!(result, PayOutcome::Paid { .. }), "{result:?}");
    assert_eq!(
        w.rail.selections().last().unwrap().0[0].payload.as_str(),
        "lno1changed"
    );
}

#[tokio::test]
async fn test_publication_expired_original_batch_still_waits_at_the_same_counter() {
    use pubky_dispatch_client::app::{KeptBatchDrop, KeptBatchStatus};
    use pubky_dispatch_client::testing::Fault;

    let w = World::new();
    let mut shop = w.shop().await;
    let _wallet = w.wallet("wallet").await;
    let recipient = w.alice_id();
    shop.app_mut().invite(&recipient).await.unwrap();
    let target = target(&shop, &recipient, 1);
    let key = shop.app().record_key(&target).unwrap();
    w.bob.dispatch().fail_next(Fault::LoseAnswer {
        path: "/ops".into(),
    });
    let lost = shop
        .publish_list_to(recipient, offered("lno1original"))
        .await
        .unwrap_err();
    let batch = lost.kept_batch().unwrap();
    let owned = shop.app().queued_messages("paykit").await.unwrap();
    let original = owned.iter().find(|m| m.kept_batch == Some(batch)).unwrap();
    assert_eq!(w.record_writes(&w.bob, &key), 1);
    w.clock.advance_ms(31 * 24 * crate::common::HOUR_MS);
    shop.app_mut().receive_and_look_up(None).await.unwrap();
    assert!(matches!(
        shop.app().kept_batch(batch).await.unwrap(),
        Some(KeptBatchStatus::Dropped {
            reason: KeptBatchDrop::Uncertain,
            ..
        })
    ));
    let RecordRead::Fresh(held) = shop.app_mut().read_record_fresh(&target).await.unwrap() else {
        panic!("the signed counter is still current")
    };
    let held = ListPublicationRecord::read(held.content.value().unwrap()).unwrap();
    assert_eq!(held.msg_id, original.msg_id);
    assert_eq!(held.message_hash, original.hash);
    let result = shop
        .publish_list_to(recipient, offered("lno1replacement"))
        .await;
    assert!(
        matches!(
            result.as_ref().err().and_then(|e| e.refusal()),
            Some(paykit_sdk::Refusal::HeldForUser(
                paykit_sdk::HeldForUserReason::Unresolved(_)
            ))
        ),
        "{result:?}"
    );
    assert_eq!(w.record_writes(&w.bob, &key), 1);
    assert!(shop
        .app()
        .sent_to(&recipient, 0, u64::MAX)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn test_publication_imported_original_settles_before_a_new_generation_list() {
    use pubky_dispatch_client::app::{AppEvent, KeptBatchStatus};
    use pubky_dispatch_client::testing::Fault;
    use pubky_dispatch_core::records::Inbox;
    const NEXT: &str = "https://moved-merchant.example";
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let recipient = w.alice_id();
    shop.app_mut().invite(&recipient).await.unwrap();
    let first_key = shop
        .app()
        .record_key(&target(&shop, &recipient, 1))
        .unwrap();
    w.bob.dispatch().fail_next(Fault::LoseAnswer {
        path: "/ops".into(),
    });
    let lost = shop
        .publish_list_to(recipient, offered("lno1old"))
        .await
        .unwrap_err();
    let batch = lost.kept_batch().unwrap();
    assert_eq!(w.record_writes(&w.bob, &first_key), 1);
    let next = w.bob.dispatch().import_into_at([85; 32], NEXT);
    w.router.add_dispatch(NEXT, &next);
    let changed = w
        .bob
        .sign_next(|body| {
            body.generation = 2;
            body.inbox = Inbox::new(NEXT, next.service_key());
        })
        .unwrap();
    next.deliver_identity(&changed).unwrap();
    shop.app_mut().refresh_identity().await.unwrap();
    let report = shop.app_mut().receive_and_look_up(None).await.unwrap();
    assert!(
        report
            .events
            .iter()
            .any(|e| matches!(e, AppEvent::KeptBatchApplied {batch_id} if *batch_id==batch)),
        "{:?}",
        report.events
    );
    assert!(matches!(
        shop.app().kept_batch(batch).await.unwrap(),
        Some(KeptBatchStatus::Applied { .. })
    ));
    assert_eq!(shop.app().own_identity().generation(), 2);
    let current = target(&shop, &recipient, 2);
    let key = shop.app().record_key(&current).unwrap();
    assert!(next.record(&key).is_none());
    shop.publish_list_to(recipient, offered("lno1afterimport"))
        .await
        .unwrap();
    let RecordRead::Fresh(held) = shop.app_mut().read_record_fresh(&current).await.unwrap() else {
        panic!("no current publication")
    };
    let issued = ListPublicationRecord::read(held.content.value().unwrap()).unwrap();
    assert_eq!((issued.generation, issued.counter), (2, 1));
    wallet.receive(None).await.unwrap();
    let paid = wallet
        .pay_without_request(UnrequestedPayment::new(w.bob_id(), btc("0.001")))
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }));
    assert_eq!(
        w.rail.selections().last().unwrap().0[0].payload.as_str(),
        "lno1afterimport"
    );
}

#[tokio::test]
async fn test_publication_restored_contact_needs_a_new_sharing_choice() {
    use crate::common::store;
    use paykit_sdk::{PaykitConfig, Refusal};

    let w = World::new();
    let mut shop = w.shop().await;
    let mut wallet = w.wallet("wallet").await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    shop.publish_list_to(w.alice_id(), offered("lno1before"))
        .await
        .unwrap();
    wallet.receive(None).await.unwrap();
    let backup = shop.backup().await.unwrap();
    shop.withdraw_list_from(w.alice_id()).await.unwrap();
    wallet.receive(None).await.unwrap();
    drop(shop);

    let mut shop = Paykit::restore(
        w.env(&w.bob, store()),
        PaykitConfig::default(),
        &backup,
        w.rail.clone(),
        w.timer(),
    )
    .await
    .unwrap();
    shop.receive(None).await.unwrap();
    wallet.receive(None).await.unwrap();
    let current = target(&shop, &w.alice_id(), shop.app().own_identity().generation());
    let key = shop.app().record_key(&current).unwrap();
    let withdrawn = w.record_writes(&w.bob, &key);
    assert_eq!(withdrawn, 3, "one issue and both withdrawals");
    let before_reset = wallet
        .pay_without_request(UnrequestedPayment::new(w.bob_id(), btc("0.001")))
        .await
        .outcome;
    assert!(
        matches!(
            before_reset.as_ref().err().and_then(|e| e.refusal()),
            Some(Refusal::NoDestination(_))
        ),
        "{before_reset:?}"
    );
    shop.receive(None).await.unwrap();
    wallet.receive(None).await.unwrap();
    let held = wallet
        .pay_without_request(UnrequestedPayment::new(w.bob_id(), btc("0.001")))
        .await
        .outcome;
    assert!(
        matches!(
            held.as_ref().err().and_then(|e| e.refusal()),
            Some(Refusal::NoDestination(_))
        ),
        "payment {held:?}, selected {:?}, counter writes {}",
        w.rail
            .selections()
            .last()
            .map(|s| s.0[0].payload.as_str().to_owned()),
        w.record_writes(&w.bob, &key)
    );
    assert_eq!(w.record_writes(&w.bob, &key), withdrawn);
    assert!(w.rail.all_executions().is_empty());

    shop.publish_list_to(w.alice_id(), offered("lno1after"))
        .await
        .unwrap();
    wallet.receive(None).await.unwrap();
    assert_eq!(w.record_writes(&w.bob, &key), withdrawn + 1);
    let paid = wallet
        .pay_without_request(UnrequestedPayment::new(w.bob_id(), btc("0.001")))
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    assert_eq!(
        w.rail.selections().last().unwrap().0[0].payload.as_str(),
        "lno1after"
    );
}

async fn interrupted_keep(after_commit: bool) {
    use crate::common::FailNextKeep;
    use paykit_sdk::{AppScopes, PaykitConfig};

    use pubky_dispatch_client::store::StateStore;
    use std::sync::Arc;

    let w = World::new();
    let disk = Arc::new(FailNextKeep::default());
    let storage = disk.clone() as Arc<dyn StateStore>;
    let mut shop = w
        .join_with(
            &w.bob,
            "publisher",
            AppScopes::new().request().build().unwrap(),
            PaykitConfig::default(),
            storage.clone(),
        )
        .await;
    let mut wallet = w.wallet("wallet").await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    let publisher = shop.app_id();
    let before = w.bob.dispatch().applied().len();
    if after_commit {
        disk.lose_keep_answer();
    } else {
        disk.fail_before_keep();
    }
    let err = shop
        .publish_list_to(
            w.alice_id(),
            [(endpoint("btc-lightning-bolt12"), reusable("lno1unsent"))]
                .into_iter()
                .collect(),
        )
        .await
        .unwrap_err();
    assert_eq!(err.kept_batch().is_some(), after_commit, "{err}");
    assert_eq!(w.bob.dispatch().applied().len(), before);
    drop(shop);
    let mut shop = w
        .load_on_clock(&w.bob, storage, publisher, w.clock.clone())
        .await;
    let kept = shop.app().queued_messages("paykit").await.unwrap();
    assert_eq!(kept.len(), usize::from(after_commit));
    if after_commit {
        let batch = kept[0].kept_batch.unwrap();
        assert_eq!(Some(batch), err.kept_batch());
        let pending = shop
            .publish_list_to(
                w.alice_id(),
                [(endpoint("btc-lightning-bolt12"), reusable("lno1unsent"))]
                    .into_iter()
                    .collect(),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(pending.refusal(), Some(paykit_sdk::Refusal::NotNow(_))),
            "{pending}"
        );
        shop.app_mut().receive_and_look_up(None).await.unwrap();
        assert!(matches!(
            shop.app().kept_batch(batch).await.unwrap(),
            Some(pubky_dispatch_client::app::KeptBatchStatus::Applied { .. })
        ));
    }

    shop.receive(None).await.unwrap();
    shop.publish_list_to(
        w.alice_id(),
        [(endpoint("btc-lightning-bolt12"), reusable("lno1unsent"))]
            .into_iter()
            .collect(),
    )
    .await
    .unwrap();
    wallet.receive(None).await.unwrap();
    let paid = wallet
        .pay_without_request(UnrequestedPayment::new(w.bob_id(), btc("0.001")))
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }));
    assert_eq!(
        w.rail.selections().last().unwrap().0[0].payload.as_str(),
        "lno1unsent"
    );
}

#[tokio::test]
async fn test_publication_resumes_when_its_first_batch_was_never_kept() {
    interrupted_keep(false).await;
}

#[tokio::test]
async fn test_publication_reloads_the_original_after_its_first_keep_answer_is_lost() {
    interrupted_keep(true).await;
}

#[tokio::test]
async fn test_publication_later_provider_refusal_does_not_release_the_lost_original() {
    use pubky_dispatch_client::app::{KeptBatchDrop, KeptBatchStatus};
    use pubky_dispatch_client::testing::{Fault, ScriptedDispatch};
    use pubky_dispatch_core::records::Inbox;
    const NEXT: &str = "https://recovered-merchant.example";
    let w = World::new();
    let mut shop = w.shop().await;
    let _wallet = w.wallet("wallet").await;
    let recipient = w.alice_id();
    shop.app_mut().invite(&recipient).await.unwrap();
    let old = shop
        .app()
        .record_key(&target(&shop, &recipient, 1))
        .unwrap();
    w.bob.dispatch().fail_next(Fault::LoseAnswer {
        path: "/ops".into(),
    });
    let original = shop
        .publish_list_to(recipient, offered("lno1first"))
        .await
        .unwrap_err()
        .kept_batch()
        .unwrap();
    assert_eq!(w.record_writes(&w.bob, &old), 1);
    assert!(matches!(
        shop.app().kept_batch(original).await.unwrap(),
        Some(KeptBatchStatus::Kept {
            sent_at_ms: Some(_),
            ..
        })
    ));
    let next =
        ScriptedDispatch::recovering(w.bob.identity().key(), [93; 32], w.clock.clone(), 2, 1)
            .unwrap();
    let doc = w
        .bob
        .sign_next(|b| {
            b.generation = 2;
            b.inbox = Inbox::new(NEXT, next.service_key());
            b.recovery_from = Some(1);
        })
        .unwrap();
    next.deliver_identity(&doc).unwrap();
    w.router.remove(crate::common::BOB_ORIGIN);
    w.router.add_dispatch(NEXT, &next);
    shop.app_mut().refresh_identity().await.unwrap();
    shop.app_mut().follow_provider().await.unwrap();
    assert!(matches!(shop.app().kept_batch(original).await.unwrap(),
        Some(KeptBatchStatus::Kept {wire_batch_id,sent_at_ms: None}) if wire_batch_id!=original));
    // The replacement provider cannot apply the counter write for generation one.
    for _ in 0..4 {
        let _report = shop.app_mut().receive_and_look_up(None).await;
    }
    let ended = shop.app().kept_batch(original).await.unwrap();
    assert!(
        matches!(
            ended,
            Some(KeptBatchStatus::Dropped {
                reason: KeptBatchDrop::Refused { .. } | KeptBatchDrop::Unsent,
                ..
            })
        ),
        "{ended:?}"
    );
    let issue = shop
        .publish_list_to(recipient, offered("lno1afterloss"))
        .await;
    assert!(
        matches!(issue.as_ref().err().and_then(|e|e.refusal()),
        Some(paykit_sdk::Refusal::HeldForUser(paykit_sdk::HeldForUserReason::Unresolved(reason))) if reason.contains("previous publication")),
        "{issue:?}"
    );
    let current = shop
        .app()
        .record_key(&target(&shop, &recipient, 2))
        .unwrap();
    assert!(next.record(&current).is_none());
}

#[tokio::test]
async fn test_publication_older_in_place_restore_retains_the_later_unresolved_recipient() {
    use crate::common::store;
    use paykit_sdk::{AppScopes, PaykitConfig, Refusal};
    use pubky_dispatch_client::testing::Fault;
    let w = World::new();
    let storage = store();
    let mut shop = w
        .join_with(
            &w.bob,
            "publisher",
            AppScopes::new().request().build().unwrap(),
            PaykitConfig::default(),
            storage.clone(),
        )
        .await;
    let mut wallet = w.wallet("wallet").await;
    let mut other = w
        .join(&w.carol, "other", AppScopes::new().pay().build().unwrap())
        .await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    shop.app_mut().invite(&other.identity()).await.unwrap();
    other.app_mut().invite(&w.bob_id()).await.unwrap();
    let backup = shop.backup().await.unwrap();
    let recipient = w.alice_id();
    let first = shop
        .app()
        .record_key(&target(&shop, &recipient, 1))
        .unwrap();
    w.bob.dispatch().fail_next(Fault::LoseAnswer {
        path: "/ops".into(),
    });
    let original = shop
        .publish_list_to(recipient, offered("lno1first"))
        .await
        .unwrap_err()
        .kept_batch()
        .unwrap();
    assert_eq!(w.record_writes(&w.bob, &first), 1);
    drop(shop);
    let mut shop = Paykit::restore(
        w.env(&w.bob, storage),
        PaykitConfig::default(),
        &backup,
        w.rail.clone(),
        w.timer(),
    )
    .await
    .unwrap();
    assert!(shop.app().kept_batch(original).await.unwrap().is_none());
    shop.receive(None).await.unwrap();
    let held = shop
        .publish_list_to(recipient, offered("lno1other"))
        .await
        .unwrap_err();
    assert!(
        matches!(held.refusal(), Some(Refusal::HeldForUser(paykit_sdk::HeldForUserReason::Unresolved(reason))) if reason.contains("previous publication")),
        "{held}"
    );
    assert_eq!(w.record_writes(&w.bob, &first), 1);
    shop.publish_list_to(other.identity(), offered("lno1other"))
        .await
        .unwrap();
    other.receive(None).await.unwrap();
    let paid = other
        .pay_without_request(UnrequestedPayment::new(w.bob_id(), btc("0.001")))
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    assert_eq!(
        w.rail.selections().last().unwrap().0[0].payload.as_str(),
        "lno1other"
    );
}

#[tokio::test]
async fn test_publication_requires_a_current_own_identity_after_reading_the_counter() {
    use crate::common::{store, ReadHook};
    use paykit_sdk::{AppScopes, PaykitConfig, Refusal};
    use std::sync::Arc;

    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let hook = Arc::new(ReadHook::new(w.router.clone()));
    let mut shop = w
        .join_through(
            &w.bob,
            "publisher",
            AppScopes::new().request().build().unwrap(),
            PaykitConfig::default(),
            store(),
            hook.clone(),
        )
        .await;
    let recipient = wallet.identity();
    let owner = shop.identity();
    shop.app_mut().invite(&recipient).await.unwrap();
    wallet.app_mut().invite(&owner).await.unwrap();
    let held = w.homeserver.identity_doc(&owner).unwrap();
    let key = shop
        .app()
        .record_key(&target(&shop, &recipient, held.generation()))
        .unwrap();
    let clock = w.clock.clone();
    let homeserver = w.homeserver.clone();
    hook.after_read(
        &format!("records/{}", pubky_dispatch_core::enc::b64(&key)),
        move || {
            clock.advance_ms(60_000);
            homeserver.remove(owner, pubky_dispatch_core::records::IDENTITY_PATH);
        },
    );
    let denied = shop
        .publish_list_to(recipient, offered("lno1current"))
        .await
        .unwrap_err();
    assert!(hook.fired());
    assert!(
        matches!(denied.refusal(), Some(Refusal::IdentityUnavailable(_))),
        "{denied}"
    );
    assert_eq!(w.record_writes(&w.bob, &key), 0);
    assert!(shop
        .app()
        .queued_messages("paykit")
        .await
        .unwrap()
        .is_empty());
    w.homeserver.publish(&held).unwrap();
    shop.publish_list_to(recipient, offered("lno1current"))
        .await
        .unwrap();
    wallet.receive(None).await.unwrap();
    let paid = wallet
        .pay_without_request(UnrequestedPayment::new(owner, btc("0.001")))
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }));
    assert_eq!(w.record_writes(&w.bob, &key), 1);
}

#[tokio::test]
async fn test_publication_restored_pending_batch_needs_its_matching_applied_write() {
    use crate::common::store;
    use paykit_sdk::{AppScopes, PaykitConfig, Refusal};
    use pubky_dispatch_client::testing::Fault;

    let w = World::new();
    let disk = store();
    let recipient = w.alice_id();
    let mut shop = w
        .join_with(
            &w.bob,
            "publisher",
            AppScopes::new().request().build().unwrap(),
            PaykitConfig::default(),
            disk.clone(),
        )
        .await;
    let _wallet = w.wallet("wallet").await;
    shop.app_mut().invite(&recipient).await.unwrap();
    w.bob.dispatch().fail_next(Fault::LoseAnswer {
        path: "/ops".into(),
    });
    let batch = shop
        .publish_list_to(recipient, offered("lno1original"))
        .await
        .unwrap_err()
        .kept_batch()
        .unwrap();
    let backup = shop.backup().await.unwrap();
    let mut elsewhere = Paykit::restore(
        w.env(&w.bob, store()),
        PaykitConfig::default(),
        &backup,
        w.rail.clone(),
        w.timer(),
    )
    .await
    .unwrap();
    elsewhere.receive(None).await.unwrap();
    let no_outcome = elsewhere
        .publish_list_to(recipient, offered("lno1new"))
        .await
        .unwrap_err();
    assert!(
        matches!(no_outcome.refusal(),Some(Refusal::HeldForUser(paykit_sdk::HeldForUserReason::Unresolved(reason))) if reason.contains("previous publication")),
        "{no_outcome}"
    );
    drop(elsewhere);
    shop.app_mut().receive_and_look_up(None).await.unwrap();
    assert!(matches!(
        shop.app().kept_batch(batch).await.unwrap(),
        Some(pubky_dispatch_client::app::KeptBatchStatus::Applied { .. })
    ));
    let original = target(&shop, &recipient, 1);
    let key = shop.app().record_key(&original).unwrap();
    assert_eq!(w.record_writes(&w.bob, &key), 1);
    drop(shop);
    let mut restored = Paykit::restore(
        w.env(&w.bob, disk),
        PaykitConfig::default(),
        &backup,
        w.rail.clone(),
        w.timer(),
    )
    .await
    .unwrap();
    restored.receive(None).await.unwrap();
    assert_eq!(
        w.record_writes(&w.bob, &key),
        2,
        "verified earlier application permits the restore withdrawal"
    );
    assert_eq!(
        w.record_writes(&w.bob, &key),
        2,
        "restore did not renew sharing permission"
    );
    restored
        .publish_list_to(recipient, offered("lno1new"))
        .await
        .unwrap();
    assert_eq!(w.record_writes(&w.bob, &key), 3);
}

#[tokio::test]
async fn test_publication_observed_by_a_second_installation_survives_selected_restore() {
    use crate::common::store;
    use paykit_sdk::PaykitConfig;
    use pubky_dispatch_core::enc::b64;

    let w = World::new();
    let mut publisher = w.shop().await;
    let _wallet = w.wallet("wallet").await;
    let initial = publisher.backup().await.unwrap();
    let mut observer = Paykit::restore(
        w.env(&w.bob, store()),
        PaykitConfig::default(),
        &initial,
        w.rail.clone(),
        w.timer(),
    )
    .await
    .unwrap();
    observer.receive(None).await.unwrap();
    let recipient = w.alice_id();
    let counter = target(&publisher, &recipient, 1);
    let key = publisher.app().record_key(&counter).unwrap();

    publisher
        .publish_list_to(recipient, offered("lno1observed"))
        .await
        .unwrap();
    let RecordRead::Fresh(current) = observer
        .app_mut()
        .read_record_fresh(&counter)
        .await
        .unwrap()
    else {
        panic!("the publisher's original issue must be current")
    };
    let issued = ListPublicationRecord::read(current.content.value().unwrap()).unwrap();
    let at = format!("lhi/{}", b64(&key));
    let history = observer
        .app()
        .protocol_get("paykit", at.as_bytes())
        .await
        .unwrap()
        .unwrap();
    let stored: serde_json::Value = serde_json::from_slice(&history).unwrap();
    let floor =
        ListPublicationRecord::read(&serde_json::to_vec(&stored["d"]["floor"]).unwrap()).unwrap();
    assert_eq!(floor, issued);
    // This installation only read the counter. It never prepared or applied this issue.
    let reservation = format!("lres/{}", b64(&recipient));
    assert!(observer
        .app()
        .protocol_get("paykit", reservation.as_bytes())
        .await
        .unwrap()
        .is_none());

    let selected = observer.backup().await.unwrap();
    drop(observer);
    let mut restored = Paykit::restore(
        w.env(&w.bob, store()),
        PaykitConfig::default(),
        &selected,
        w.rail.clone(),
        w.timer(),
    )
    .await
    .unwrap();
    assert_eq!(
        restored
            .app()
            .protocol_get("paykit", at.as_bytes())
            .await
            .unwrap()
            .unwrap(),
        history
    );
    assert!(restored.publication_conflicts().await.unwrap().is_empty());
    restored.receive(None).await.unwrap();
    let RecordRead::Fresh(current) = restored
        .app_mut()
        .read_record_fresh(&counter)
        .await
        .unwrap()
    else {
        panic!("the restored withdrawal must be current")
    };
    let withdrawal = ListPublicationRecord::read(current.content.value().unwrap()).unwrap();
    assert_eq!(withdrawal.counter, issued.counter + 1);
    assert_ne!(withdrawal.msg_id, issued.msg_id);
    assert_ne!(withdrawal.message_hash, issued.message_hash);
    assert_eq!(w.record_writes(&w.bob, &key), 2);
}

#[tokio::test]
async fn test_publication_retained_report_remains_available_after_selling_scope_is_removed() {
    use paykit_sdk::AppScopes;
    use pubky_dispatch_client::app::LocalWrite;
    use pubky_dispatch_core::enc::b64;

    let w = World::new();
    let mut app = w
        .join(
            &w.alice,
            "wallet",
            AppScopes::new().request().build().unwrap(),
        )
        .await;
    let mut payer = w
        .join(&w.bob, "payer", AppScopes::new().pay().build().unwrap())
        .await;
    payer.app_mut().invite(&w.alice_id()).await.unwrap();
    let contact = w.bob_id();
    let key = app.app().record_key(&target(&app, &contact, 1)).unwrap();
    let at = format!("lhi/{}", b64(&key));
    app.publish_list_to(contact, offered("lno1first"))
        .await
        .unwrap();
    let first = app.app().shared_record(&key).await.unwrap().unwrap();
    app.publish_list_to(contact, offered("lno1second"))
        .await
        .unwrap();
    let second = app.app().shared_record(&key).await.unwrap().unwrap();
    let first_value: serde_json::Value =
        serde_json::from_slice(first.content.value().unwrap()).unwrap();
    let second_value: serde_json::Value =
        serde_json::from_slice(second.content.value().unwrap()).unwrap();
    // Supply the existing owner-local warning about these two genuine issues. Reading or
    // acknowledging it requires no shared-counter read and never changes their floor.
    let mut state: serde_json::Value = serde_json::from_slice(
        &app.app()
            .protocol_get("paykit", at.as_bytes())
            .await
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    state["d"]["conflict"] = serde_json::json!({
        "application_hash": b64(&[44;32]), "other_applications": false, "held": second_value, "refused": first_value,
    });
    app.app_mut()
        .protocol_commit(
            "paykit",
            &[LocalWrite::Put {
                key: at.as_bytes().to_vec(),
                value: serde_json::to_vec(&state).unwrap(),
            }],
        )
        .await
        .unwrap();
    let report = app.publication_conflicts().await.unwrap().pop().unwrap();
    let old = app.app().cert().clone();
    let narrowed = crate::certificate::renew(
        &w,
        app.app_id(),
        &AppScopes::new().contacts().build().unwrap(),
        1_000,
    );
    crate::certificate::list(&w, app.app_id(), &old, &narrowed);
    w.clock.advance_ms(1_000);
    app.receive(None).await.unwrap();
    assert_eq!(app.app().cert().hash(), narrowed.hash());
    assert!(!app.app().cert().holds_scope("paykit_request"));
    assert_eq!(
        app.publication_conflicts().await.unwrap(),
        vec![report.clone()]
    );
    app.acknowledge_publication_conflict(&report).await.unwrap();
    assert!(app.publication_conflicts().await.unwrap().is_empty());
    let after: serde_json::Value = serde_json::from_slice(
        &app.app()
            .protocol_get("paykit", at.as_bytes())
            .await
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(after["d"]["floor"], state["d"]["floor"]);
    let refusal = app
        .publish_list_to(contact, offered("lno1withoutauthority"))
        .await
        .unwrap_err();
    assert!(
        matches!(refusal.refusal(), Some(paykit_sdk::Refusal::ScopeMissing(scope)) if scope == "paykit_request"),
        "{refusal}"
    );
    assert_eq!(w.record_writes(&w.alice, &key), 2);
}

#[tokio::test]
async fn test_publication_labelled_seller_can_ask_and_pay_as_a_payer() {
    use paykit_lib::{kinds::Kind, Label};
    use paykit_sdk::{AppScopes, PayOptions, Refusal};
    use pubky_dispatch_client::app::AppEvent;

    let w = World::new();
    let label = Label::parse("shop1").unwrap();
    let mut payer = w
        .join(
            &w.alice,
            "wallet",
            AppScopes::new()
                .pay()
                .request_label(&label)
                .build()
                .unwrap(),
        )
        .await;
    let mut publisher = w.shop().await;
    let mut shop = w.labelled_shop("seller-wallet", "shop1").await;
    let asks = Kind::PrivatePaymentListRequest.as_str();
    let accepts = |app: &Paykit, kind: &str| {
        pubky_dispatch_core::records::AppRecord::verify(app.app().record(), &app.identity())
            .unwrap()
            .body()
            .accepts
            .iter()
            .any(|name| name == kind)
    };
    assert!(accepts(&publisher, asks));
    assert!(!accepts(&shop, asks));
    assert!(!accepts(&payer, asks));
    assert!(accepts(&payer, Kind::PrivatePaymentList.as_str()));
    assert!(accepts(&shop, Kind::PaymentProof.as_str()));
    let prior = shop.app().queued_messages("paykit").await.unwrap();
    assert!(shop
        .publish_list_to(w.alice_id(), offered("lno1shop"))
        .await
        .is_err());
    assert_eq!(
        shop.app().queued_messages("paykit").await.unwrap().len(),
        prior.len()
    );
    let key = publisher
        .app()
        .record_key(&target(&shop, &w.alice_id(), 1))
        .unwrap();
    assert_eq!(w.record_writes(&w.bob, &key), 0);

    payer.app_mut().invite(&w.bob_id()).await.unwrap();
    publisher.app_mut().invite(&w.alice_id()).await.unwrap();
    let payment = || {
        UnrequestedPayment::new(w.bob_id(), btc("0.001"))
            .with_options(PayOptions::default().with_endpoint(endpoint("btc-lightning-bolt12")))
    };
    let refusal = payer
        .pay_without_request(payment())
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(refusal.refusal(), Some(Refusal::WaitingForList { .. })),
        "{refusal}"
    );
    let received =
        |e: &AppEvent| matches!(e, AppEvent::MessageReceived { kind, .. } if kind == asks);
    assert!(publisher
        .receive(None)
        .await
        .unwrap()
        .report
        .events
        .iter()
        .any(received));
    assert!(!shop
        .receive(None)
        .await
        .unwrap()
        .report
        .events
        .iter()
        .any(received));
    publisher
        .publish_list_to(w.alice_id(), offered("lno1plain"))
        .await
        .unwrap();
    payer.receive(None).await.unwrap();
    let result = payer.pay_without_request(payment()).await.outcome.unwrap();
    assert!(matches!(result, PayOutcome::Paid { .. }), "{result:?}");
    assert_eq!(
        w.rail.selections().last().unwrap().0[0].payload.as_str(),
        "lno1plain"
    );
}

#[tokio::test]
async fn test_publication_restored_while_labelled_discovers_a_former_recipient_when_plain_again() {
    use crate::common::store;
    use paykit_lib::Label;
    use paykit_sdk::{AppScopes, PaykitConfig};
    use pubky_dispatch_client::app::Delivery;

    let w = World::new();
    let labelled = AppScopes::new()
        .request_label(&Label::parse("shop1").unwrap())
        .build()
        .unwrap();
    let plain = AppScopes::new().request().build().unwrap();
    let mut app = w.join(&w.alice, "wallet", labelled.clone()).await;
    let mut buyer = w
        .join(&w.bob, "payer", AppScopes::new().pay().build().unwrap())
        .await;
    let backup = app.backup().await.unwrap();
    let renew = |app: &Paykit, requested| {
        let old = app.app().cert().clone();
        let cert = crate::certificate::renew(&w, app.app_id(), requested, 1_000);
        crate::certificate::list(&w, app.app_id(), &old, &cert);
        crate::certificate::store_bundle(&w, app.app_id(), &cert);
        w.clock.advance_ms(1_000);
        cert
    };
    let authorized = renew(&app, &plain);
    receive_and_send(&mut app).await;
    receive_and_send(&mut app).await;
    assert_eq!(app.app().cert().hash(), authorized.hash());
    let counter = target(&app, &w.bob_id(), 1);
    let key = app.app().record_key(&counter).unwrap();
    app.publish_list_to(w.bob_id(), offered("lno1original"))
        .await
        .unwrap();
    let first = app.app().shared_record(&key).await.unwrap().unwrap();
    let issue = ListPublicationRecord::read(first.content.value().unwrap()).unwrap();
    assert!(matches!(
        app.app().delivery(&issue.msg_id).await.unwrap(),
        Some(Delivery::Queued { .. })
    ));
    let limited = renew(&app, &labelled);
    receive_and_send(&mut app).await;
    assert_eq!(app.app().cert().hash(), limited.hash());
    buyer.app_mut().invite(&w.alice_id()).await.unwrap();
    let queued = app.app().queued_messages("paykit").await.unwrap();
    assert!(queued
        .iter()
        .any(|entry| entry.msg_id == issue.msg_id && !entry.may_send));
    assert!(matches!(
        app.app_mut().flush_message(&issue.msg_id).await.unwrap(),
        Some(Delivery::Queued { .. })
    ));
    assert!(app
        .app()
        .sent_to(&w.bob_id(), 0, u64::MAX)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(w.record_writes(&w.alice, &key), 1);
    drop(app);

    let mut restored = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        w.rail.clone(),
        w.timer(),
    )
    .await
    .unwrap();
    receive_and_send(&mut restored).await;
    assert_eq!(restored.app().cert().hash(), limited.hash());
    assert_eq!(w.record_writes(&w.alice, &key), 1);
    let authorized = renew(&restored, &plain);
    let grant = receive_and_send(&mut restored).await;
    assert_eq!(restored.app().cert().hash(), authorized.hash());
    let epoch = restored.app().own_identity().body().data_epoch;
    if restored.app().scope_key(epoch, "paykit_request").is_none() {
        assert!(grant.scope_keys_awaited);
        assert_eq!(w.record_writes(&w.alice, &key), 1);
        assert!(restored
            .app()
            .sent_to(&w.bob_id(), 0, u64::MAX)
            .await
            .unwrap()
            .is_empty());
        w.clock.advance_ms(1_000);
        receive_and_send(&mut restored).await;
    }
    assert_eq!(w.record_writes(&w.alice, &key), 2);
    let record = restored.app().shared_record(&key).await.unwrap().unwrap();
    let withdrawal = ListPublicationRecord::read(record.content.value().unwrap()).unwrap();
    assert_eq!(withdrawal.counter, issue.counter + 1);
    let delivered = restored
        .app()
        .sent_to(&w.bob_id(), 0, u64::MAX)
        .await
        .unwrap();
    assert_eq!(delivered.len(), 1);
    let body: serde_json::Value = serde_json::from_slice(delivered[0].plaintext.json()).unwrap();
    assert_eq!(body["msg_id"], withdrawal.msg_id);
    assert_eq!(body["body"]["payment_endpoints"], serde_json::json!({}));
}

pub(crate) async fn request_list(
    wallet: &mut Paykit,
    shop: &mut Paykit,
    app_id: impl Into<Option<[u8; 16]>>,
    held_version: Option<paykit_lib::ListVersion>,
) {
    let id = send_list_request(wallet, shop, app_id, held_version).await;
    assert!(receive_and_send(shop).await.applied.contains(&id));
}

pub(crate) async fn send_list_request(
    wallet: &mut Paykit,
    shop: &Paykit,
    app_id: impl Into<Option<[u8; 16]>>,
    held_version: Option<paykit_lib::ListVersion>,
) -> String {
    let body = paykit_lib::bodies::PrivatePaymentListRequest {
        app_id: app_id.into(),
        held_version,
    }
    .to_body()
    .unwrap();
    // A list request goes only on a fresh copy of the deny list (Paykit spec 8.1).
    wallet.flush().await.unwrap();
    let id = wallet
        .app_mut()
        .queue(pubky_dispatch_client::app::OutgoingMessage::new(
            shop.identity(),
            paykit_lib::Kind::PrivatePaymentListRequest.as_str(),
            body,
        ))
        .await
        .unwrap();
    let delivery = wallet.flush_message_in_delivery(&id).await.unwrap();
    assert!(matches!(
        delivery,
        Some(pubky_dispatch_client::app::Delivery::Accepted { .. })
    ));
    id
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Published {
    pub(crate) version: paykit_lib::ListVersion,
    id: String,
    hash: [u8; 32],
    pub(crate) repeats: usize,
    withdrawn: bool,
}

/// That the newest list signed to `to`, unless a hold keeps it, had a try: a look at the lists
/// sent would miss one a receive only queued.
async fn assert_lists_tried(shop: &Paykit, to: &[u8; 32]) {
    use pubky_dispatch_client::app::Delivery;
    let at = format!("lres/{}", pubky_dispatch_core::enc::b64(to));
    let app = shop.app();
    let Some(newest) = app.protocol_get("paykit", at.as_bytes()).await.unwrap() else {
        return;
    };
    let newest: serde_json::Value = serde_json::from_slice(&newest).unwrap();
    let newest = newest["d"]["id"].as_str().unwrap();
    for queued in app.queued_messages("paykit").await.unwrap() {
        let held = queued.held || queued.restore_held || queued.counterparty_held;
        if queued.msg_id != newest || held || queued.resend {
            continue;
        }
        let delivery = app.delivery(newest).await.unwrap();
        assert!(
            !matches!(delivery, Some(Delivery::Queued { tries: 0, .. })),
            "a list is queued and no flush tried it"
        );
    }
}

pub(crate) async fn published(shop: &Paykit, wallet: &Paykit) -> Vec<Published> {
    assert_lists_tried(shop, &wallet.identity()).await;
    let mut issues = Vec::new();
    for sent in shop
        .app()
        .sent_to(&wallet.identity(), 0, u64::MAX)
        .await
        .unwrap()
    {
        if sent.kind != paykit_lib::Kind::PrivatePaymentList.as_str() {
            continue;
        }
        let signed = pubky_dispatch_core::message::Message::parse(
            sent.plaintext.json(),
            paykit_lib::kinds::OPAQUE_MEMBERS,
        )
        .unwrap();
        let list = paykit_lib::bodies::PrivatePaymentList::from_body(&signed.body).unwrap();
        issues.push(Published {
            version: list.version,
            id: sent.msg_id,
            hash: sent.plaintext.hash(),
            repeats: sent.resent_at_ms.len(),
            withdrawn: list.payment_endpoints.is_empty(),
        });
    }
    issues.sort_by_key(|issue| issue.version);
    issues
}

#[derive(Clone, Copy, Debug)]
enum RequestStanding {
    Blocked,
    Flagged,
    Unknown,
}

async fn check_request_intake(standing: RequestStanding, restored: bool) {
    use crate::common::ListsStore;
    use paykit_sdk::{AppScopes, PaykitConfig};
    use std::sync::Arc;

    let w = World::new();
    let lists = Arc::new(ListsStore::default());
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w
        .join_with(
            &w.bob,
            "shop",
            AppScopes::new()
                .request()
                .manage_contacts()
                .build()
                .unwrap(),
            PaykitConfig::default(),
            lists.clone(),
        )
        .await;
    let sender = wallet.identity();
    shop.app_mut().invite(&sender).await.unwrap();
    let lists = if restored {
        let backup = shop.backup().await.unwrap();
        let fresh = Arc::new(ListsStore::default());
        drop(shop);
        shop = Paykit::restore(
            w.env(&w.bob, fresh.clone()),
            PaykitConfig::default(),
            &backup,
            w.rail.clone(),
            w.timer(),
        )
        .await
        .unwrap();
        fresh
    } else {
        shop.publish_list_to(sender, offered("lno1chosen"))
            .await
            .unwrap();
        lists
    };
    receive_and_send(&mut shop).await;
    let before = shop.app().protocol_scan("paykit", b"lrec/").await.unwrap();
    let sent = published(&shop, &wallet).await;
    assert_eq!(before.len(), usize::from(!restored));
    assert_eq!(sent.len(), before.len());
    let version = paykit_lib::ListVersion::new(1, 1).unwrap();
    let id = send_list_request(&mut wallet, &shop, shop.app_id(), Some(version)).await;
    match standing {
        RequestStanding::Blocked => shop.app_mut().deny(&sender).await.unwrap(),
        RequestStanding::Flagged => lists.flag(&sender),
        RequestStanding::Unknown => lists.lists_unknown(true),
    }
    let received = receive_and_send(&mut shop).await;
    assert_eq!(
        shop.app().protocol_scan("paykit", b"lrec/").await.unwrap(),
        before
    );
    assert_eq!(published(&shop, &wallet).await, sent);
    let unknown = matches!(standing, RequestStanding::Unknown);
    assert_eq!(received.applied.contains(&id), !unknown);
    assert_eq!(shop.spam_count(&sender).await.unwrap(), u64::from(!unknown));
    let marks = shop.app().protocol_scan("paykit", b"bd/").await.unwrap();
    assert_eq!(
        marks.len(),
        usize::from(matches!(standing, RequestStanding::Blocked))
    );
    if unknown {
        lists.lists_unknown(false);
        assert!(receive_and_send(&mut shop).await.applied.contains(&id));
        let issues = published(&shop, &wallet).await;
        assert_eq!(issues.len(), sent.len() + 1);
        assert_eq!(issues.last().unwrap().withdrawn, restored);
    }
}

#[tokio::test]
async fn test_blocked_private_list_request_only_marks_the_dropped_message() {
    for restored in [false, true] {
        check_request_intake(RequestStanding::Blocked, restored).await;
    }
}

#[tokio::test]
async fn test_flagged_private_list_request_only_counts_the_sender() {
    for restored in [false, true] {
        check_request_intake(RequestStanding::Flagged, restored).await;
    }
}

#[tokio::test]
async fn test_private_list_request_waits_for_the_senders_standing() {
    for restored in [false, true] {
        check_request_intake(RequestStanding::Unknown, restored).await;
    }
}

#[tokio::test]
async fn test_publication_answers_only_its_chosen_contact_and_resends_the_same_list_after_reload() {
    use crate::common::store;
    use paykit_sdk::{AppScopes, PaykitConfig};

    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let storage = store();
    let mut shop = w
        .join_with(
            &w.bob,
            "shop",
            AppScopes::new().request().build().unwrap(),
            PaykitConfig::default(),
            storage.clone(),
        )
        .await;
    shop.app_mut().invite(&wallet.identity()).await.unwrap();
    let publisher = shop.app_id();
    let other = wallet.app_id();
    request_list(&mut wallet, &mut shop, publisher, None).await;
    assert!(published(&shop, &wallet).await.is_empty());
    assert!(shop
        .app()
        .records_of("paykit.private_list_publications")
        .await
        .unwrap()
        .is_empty());
    shop.publish_list_to(wallet.identity(), offered("lno1current"))
        .await
        .unwrap();
    wallet.receive(None).await.unwrap();
    let result = wallet
        .pay_without_request(UnrequestedPayment::new(w.bob_id(), btc("0.001")))
        .await;
    assert!(matches!(result.outcome.unwrap(), PayOutcome::Paid { .. }));
    let first = published(&shop, &wallet).await;
    assert_eq!(first.len(), 1);
    request_list(&mut wallet, &mut shop, other, Some(first[0].version)).await;
    assert_eq!(published(&shop, &wallet).await, first);
    let day = 86_400_000;
    let now = shop.app().clock().now_ms();
    let evening = (now / day + 1) * day - 2 * 3_600_000;
    w.clock.advance_ms(if evening >= now {
        evening - now
    } else {
        evening + day - now
    });
    request_list(&mut wallet, &mut shop, publisher, Some(first[0].version)).await;
    let first_answer_at = shop.app().clock().now_ms();
    let initial = published(&shop, &wallet).await;
    assert_eq!(initial.len(), 2);
    assert_eq!(initial[1].version, first[0].version.next().unwrap());

    drop(shop);
    let mut shop = Paykit::load(
        w.env(&w.bob, storage),
        PaykitConfig::default(),
        publisher,
        w.rail.clone(),
        w.timer(),
    )
    .await
    .unwrap();
    w.clock.advance_ms(1_000);
    for (elapsed, count) in [(0, 1), (0, 1), (3_600_000, 2)] {
        w.clock.advance_ms(elapsed);
        request_list(&mut wallet, &mut shop, publisher, Some(first[0].version)).await;
        let mut expected = initial.clone();
        expected[1].repeats = count;
        assert_eq!(published(&shop, &wallet).await, expected);
    }
    wallet.receive(None).await.unwrap();
    let result = wallet
        .pay_without_request(UnrequestedPayment::new(w.bob_id(), btc("0.002")))
        .await;
    assert!(matches!(result.outcome.unwrap(), PayOutcome::Paid { .. }));

    let proofs = wallet
        .app()
        .sent_to(&w.bob_id(), 0, u64::MAX)
        .await
        .unwrap();
    let mut paid = Vec::new();
    for signed in proofs
        .iter()
        .filter(|sent| sent.kind == paykit_lib::Kind::PaymentProof.as_str())
    {
        let message = pubky_dispatch_core::message::Message::parse(
            signed.plaintext.json(),
            paykit_lib::kinds::OPAQUE_MEMBERS,
        )
        .unwrap();
        let paykit_lib::Body::PaymentProof(proof) = paykit_lib::Body::parse(&message).unwrap()
        else {
            unreachable!()
        };
        assert_eq!(proof.payment_app_id, publisher);
        paid.push(proof.list_version.unwrap());
    }
    paid.sort();
    assert_eq!(paid, [first[0].version, initial[1].version]);

    for count in 3..=5 {
        let held = published(&shop, &wallet).await.last().unwrap().version;
        if count == 3 {
            request_list(&mut wallet, &mut shop, None, None).await;
        } else {
            request_list(&mut wallet, &mut shop, publisher, Some(held)).await;
        }
        assert_eq!(published(&shop, &wallet).await.len(), count);
    }
    let held = published(&shop, &wallet).await;
    request_list(
        &mut wallet,
        &mut shop,
        publisher,
        Some(held.last().unwrap().version),
    )
    .await;
    assert_eq!(published(&shop, &wallet).await, held);
    let midnight = (first_answer_at / day + 1) * day;
    w.clock.advance_ms(midnight - shop.app().clock().now_ms());
    receive_and_send(&mut shop).await;
    assert_eq!(published(&shop, &wallet).await, held);
    w.clock
        .advance_ms(first_answer_at + day - shop.app().clock().now_ms());
    receive_and_send(&mut shop).await;
    assert_eq!(published(&shop, &wallet).await.len(), 6);
    request_list(&mut wallet, &mut shop, publisher, None).await;
    assert_eq!(published(&shop, &wallet).await.len(), 6);
    shop.publish_list_to(wallet.identity(), offered("lno1replacement"))
        .await
        .unwrap();
    let changed = published(&shop, &wallet).await;
    assert_eq!(changed.len(), 7);
    w.clock.advance_ms(2 * 3_600_000);
    receive_and_send(&mut shop).await;
    assert_eq!(published(&shop, &wallet).await, changed);
    shop.withdraw_list_from(wallet.identity()).await.unwrap();
    let withdrawal = published(&shop, &wallet).await;
    assert!(withdrawal.last().unwrap().withdrawn);
    wallet.receive(None).await.unwrap();
    let refused = wallet
        .pay_without_request(UnrequestedPayment::new(w.bob_id(), btc("0.003")))
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(
            refused.refusal(),
            Some(paykit_sdk::Refusal::NoDestination(_))
        ),
        "{refused}"
    );
    assert_eq!(w.rail.all_executions().len(), 2);
    request_list(&mut wallet, &mut shop, publisher, Some(first[0].version)).await;
    assert_eq!(published(&shop, &wallet).await, withdrawal);
}

#[tokio::test]
async fn test_publication_request_for_an_unchanged_offer_uses_the_active_generation() {
    use crate::common::BOB_ORIGIN;
    use paykit_lib::ListVersion;
    use pubky_dispatch_core::records::Inbox;

    for moved in [false, true] {
        for names_offer in [true, false] {
            let w = World::new();
            let mut wallet = w.wallet("wallet").await;
            let mut shop = w.shop().await;
            let app = shop.app_id();
            shop.app_mut().invite(&wallet.identity()).await.unwrap();
            shop.publish_list_to(wallet.identity(), offered("lno1current"))
                .await
                .unwrap();
            let first = ListVersion::new(1, 1).unwrap();
            assert_eq!(published(&shop, &wallet).await[0].version, first);

            if moved {
                let service = w.bob.dispatch().change_key_into([74; 32]);
                w.router.add_dispatch(BOB_ORIGIN, &service);
                let current = w
                    .bob
                    .sign_next(|body| {
                        body.generation = 2;
                        body.inbox = Inbox::new(BOB_ORIGIN, service.service_key());
                    })
                    .unwrap();
                service.deliver_identity(&current).unwrap();
                shop.app_mut().refresh_identity().await.unwrap();
                shop.app_mut().follow_provider().await.unwrap();
            }

            request_list(&mut wallet, &mut shop, app, names_offer.then_some(first)).await;
            let expected = if moved { (2, 1) } else { (1, 2) };
            let next = ListVersion::new(expected.0, expected.1).unwrap();
            let sent = published(&shop, &wallet).await;
            assert_eq!(
                sent.iter().map(|issue| issue.version).collect::<Vec<_>>(),
                [first, next]
            );
            assert!(!sent[1].withdrawn);
            receive_and_send(&mut shop).await;
            assert_eq!(published(&shop, &wallet).await, sent);
        }
    }
}

/// Two installations of the same publisher separately choose the payer. The second can
/// advance the shared counter without giving its signed list to the first installation.
async fn contemporaneous_publishers(
    w: &World,
) -> (
    Paykit,
    Paykit,
    Paykit,
    std::sync::Arc<dyn pubky_dispatch_client::store::StateStore>,
) {
    use crate::common::store;
    use paykit_sdk::{AppScopes, PaykitConfig};

    let wallet = w.wallet("wallet").await;
    let storage = store();
    let mut shop = w
        .join_with(
            &w.bob,
            "shop",
            AppScopes::new().request().build().unwrap(),
            PaykitConfig::default(),
            storage.clone(),
        )
        .await;
    shop.app_mut().invite(&wallet.identity()).await.unwrap();
    let backup = shop.backup().await.unwrap();
    let mut second = Paykit::restore(
        w.env(&w.bob, store()),
        PaykitConfig::default(),
        &backup,
        w.rail.clone(),
        w.timer(),
    )
    .await
    .unwrap();
    second.receive(None).await.unwrap();
    crate::common::share_keys(&mut shop, &second).await;
    for (publisher, offer) in [(&mut shop, "lno1first"), (&mut second, "lno1second")] {
        publisher
            .publish_list_to(wallet.identity(), offered(offer))
            .await
            .unwrap();
    }
    assert_eq!(shop.app_id(), second.app_id());
    assert_eq!(published(&shop, &wallet).await[0].version.counter(), 1);
    assert_eq!(published(&second, &wallet).await[0].version.counter(), 2);
    (wallet, shop, second, storage)
}

/// The other installation may have answered a request naming a version it published, so this
/// one signs nothing newer for that request alone, and its next renewal answers it.
#[tokio::test]
async fn test_publication_retains_a_named_request_after_another_installation_publishes() {
    use paykit_sdk::PaykitConfig;
    const DAY: u64 = 24 * 3_600_000;
    let w = World::new();
    let (mut wallet, mut shop, second, storage) = contemporaneous_publishers(&w).await;
    let publisher = shop.app_id();
    let recipient = wallet.identity();
    let theirs = published(&second, &wallet).await[0].version;
    let key = shop
        .app()
        .record_key(&target(&shop, &recipient, 1))
        .unwrap();
    // This installation's host changes its set, so the newest version is its own again.
    shop.publish_list_to(recipient, offered("lno1third"))
        .await
        .unwrap();
    assert_eq!(w.record_writes(&w.bob, &key), 3);
    request_list(&mut wallet, &mut shop, publisher, Some(theirs)).await;
    drop(shop);
    let mut shop = Paykit::load(
        w.env(&w.bob, storage),
        PaykitConfig::default(),
        publisher,
        w.rail.clone(),
        w.timer(),
    )
    .await
    .unwrap();
    for (later, writes) in [(DAY, 3), (HALF_LIFETIME_MS - DAY + 1, 4), (1, 4)] {
        w.clock.advance_ms(later);
        receive_and_send(&mut shop).await;
        assert_eq!(w.record_writes(&w.bob, &key), writes);
    }
    let newest = published(&shop, &wallet).await.pop().unwrap();
    assert_eq!(newest.version, version(4));
    // The renewal answered the version named: naming it again gets that same list again.
    request_list(&mut wallet, &mut shop, publisher, Some(theirs)).await;
    assert_eq!(w.record_writes(&w.bob, &key), 4);
    let repeated = published(&shop, &wallet).await.pop().unwrap();
    assert_eq!(
        (repeated.id, repeated.hash, repeated.repeats),
        (newest.id, newest.hash, 1)
    );
}

#[tokio::test]
async fn test_publication_missing_answers_age_once_across_reload_and_withdrawal() {
    use paykit_sdk::PaykitConfig;
    const DAY: u64 = 24 * 3_600_000;
    for withdraw in [false, true] {
        let w = World::new();
        let (mut wallet, mut shop, mut second, storage) = contemporaneous_publishers(&w).await;
        let publisher = shop.app_id();
        let recipient = wallet.identity();
        let key = shop
            .app()
            .record_key(&target(&shop, &recipient, 1))
            .unwrap();
        for offer in ["lno1third", "lno1fourth", "lno1fifth"] {
            second
                .publish_list_to(recipient, offered(offer))
                .await
                .unwrap();
        }
        assert_eq!(w.record_writes(&w.bob, &key), 5);
        // The host's change goes over the other installation's versions, each of which may
        // have answered a request today.
        if withdraw {
            shop.withdraw_list_from(recipient).await.unwrap();
        } else {
            shop.publish_list_to(recipient, offered("lno1sixth"))
                .await
                .unwrap();
        }
        let newest = published(&shop, &wallet).await.pop().unwrap();
        assert_eq!((newest.version, newest.withdrawn), (version(6), withdraw));
        request_list(&mut wallet, &mut shop, publisher, None).await;
        assert_eq!(w.record_writes(&w.bob, &key), 6);
        drop(shop);
        let mut shop = Paykit::load(
            w.env(&w.bob, storage),
            PaykitConfig::default(),
            publisher,
            w.rail.clone(),
            w.timer(),
        )
        .await
        .unwrap();
        w.clock.advance_ms(DAY - 1);
        shop.receive(None).await.unwrap();
        assert_eq!(w.record_writes(&w.bob, &key), 6);
        w.clock.advance_ms(1);
        shop.receive(None).await.unwrap();
        assert_eq!(
            w.record_writes(&w.bob, &key),
            if withdraw { 6 } else { 7 },
            "the original daily window elapsed"
        );
    }
}

#[tokio::test]
async fn test_publication_repeats_the_newest_signed_list_after_a_generation_change() {
    for second_installation_withdraws in [false, true] {
        repeat_across_generations(second_installation_withdraws).await;
    }
}

async fn repeat_across_generations(second_installation_withdraws: bool) {
    use crate::common::{store, BOB_ORIGIN};
    use paykit_sdk::PaykitConfig;
    use pubky_dispatch_core::records::Inbox;

    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let publisher = shop.app_id();
    let recipient = wallet.identity();
    shop.app_mut().invite(&recipient).await.unwrap();
    shop.publish_list_to(recipient, offered("lno1current"))
        .await
        .unwrap();
    let first = published(&shop, &wallet).await[0].version;
    request_list(&mut wallet, &mut shop, publisher, Some(first)).await;
    let original = published(&shop, &wallet).await;
    assert_eq!(original.len(), 2);
    assert_eq!(original[1].version, first.next().unwrap());

    let backup = shop.backup().await.unwrap();
    let service = w.bob.dispatch().change_key_into([74; 32]);
    w.router.add_dispatch(BOB_ORIGIN, &service);
    let current = w
        .bob
        .sign_next(|body| {
            body.generation = 2;
            body.inbox = Inbox::new(BOB_ORIGIN, service.service_key());
        })
        .unwrap();
    service.deliver_identity(&current).unwrap();
    shop.app_mut().refresh_identity().await.unwrap();
    shop.app_mut().follow_provider().await.unwrap();
    w.clock.advance_ms(3_600_000);
    request_list(&mut wallet, &mut shop, publisher, Some(first)).await;
    let mut expected = original;
    expected[1].repeats += 1;
    assert_eq!(published(&shop, &wallet).await, expected);
    let current_key = target(&shop, &recipient, 2);
    assert!(matches!(
        shop.app_mut()
            .read_record_fresh(&current_key)
            .await
            .unwrap(),
        RecordRead::Kept {
            record: None,
            reason: KeptReason::NotFound
        }
    ));

    if second_installation_withdraws {
        // A second installation of the same publisher withdraws this recipient's list.
        let mut restored = Paykit::restore(
            w.env(&w.bob, store()),
            PaykitConfig::default(),
            &backup,
            w.rail.clone(),
            w.timer(),
        )
        .await
        .unwrap();
        receive_and_send(&mut restored).await;
        crate::common::share_keys(&mut shop, &restored).await;
        let RecordRead::Fresh(record) = restored
            .app_mut()
            .read_record_fresh(&current_key)
            .await
            .unwrap()
        else {
            panic!("the restored publisher did not reserve its withdrawal")
        };
        let withdrawal = ListPublicationRecord::read(record.content.value().unwrap()).unwrap();
        assert_eq!((withdrawal.generation, withdrawal.counter), (2, 1));
        assert!(published(&restored, &wallet)
            .await
            .iter()
            .any(|sent| sent.withdrawn && sent.id == withdrawal.msg_id));
        w.clock.advance_ms(3_600_000);
        request_list(&mut wallet, &mut shop, publisher, Some(first)).await;
        assert_eq!(published(&shop, &wallet).await, expected);
    }
    let last = service.change_key_into([75; 32]);
    w.router.add_dispatch(BOB_ORIGIN, &last);
    let moved = w
        .bob
        .sign_next(|body| {
            body.generation = 3;
            body.inbox = Inbox::new(BOB_ORIGIN, last.service_key());
        })
        .unwrap();
    last.deliver_identity(&moved).unwrap();
    shop.app_mut().refresh_identity().await.unwrap();
    shop.app_mut().follow_provider().await.unwrap();
    w.clock.advance_ms(3_600_000);
    request_list(&mut wallet, &mut shop, publisher, Some(first)).await;
    // A missing current inventory asks the next receive to list the collection.
    receive_and_send(&mut shop).await;
    if !second_installation_withdraws {
        expected[1].repeats += 1;
    }
    assert_eq!(published(&shop, &wallet).await, expected);
    let latest = target(&shop, &recipient, 3);
    assert!(matches!(
        shop.app_mut().read_record_fresh(&latest).await.unwrap(),
        RecordRead::Kept {
            record: None,
            reason: KeptReason::NotFound
        }
    ));
}

#[tokio::test]
async fn test_publication_waits_for_an_unknown_counter_key_before_repeating_an_older_list() {
    use crate::common::{ALICE_ORIGIN, HOUR_MS};
    use crate::unrequested::store_bundle_at;
    use paykit_sdk::AppScopes;
    use pubky_dispatch_client::app::{RecordContent, Unopened};
    use pubky_dispatch_client::testing::ScriptedDispatch;
    use pubky_dispatch_core::records::Inbox;

    let w = World::new();
    let scopes = AppScopes::new().request().build().unwrap();
    let mut shop = w.join(&w.alice, "shop", scopes.clone()).await;
    let mut other = w.join(&w.alice, "other shop", scopes).await;
    let mut wallet = w
        .join(&w.bob, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    let recipient = wallet.identity();
    let publisher = shop.app_id();
    shop.app_mut().invite(&recipient).await.unwrap();
    wallet.app_mut().invite(&w.alice_id()).await.unwrap();
    shop.publish_list_to(recipient, offered("lno1original"))
        .await
        .unwrap();
    let first = published(&shop, &wallet).await[0].version;
    request_list(&mut wallet, &mut shop, publisher, Some(first)).await;
    let mut expected = published(&shop, &wallet).await;
    assert_eq!(expected.len(), 2);

    let move_to = |previous: &ScriptedDispatch, generation, secret| {
        let service = previous.change_key_into(secret);
        w.router.add_dispatch(ALICE_ORIGIN, &service);
        let doc = w
            .alice
            .sign_next(|body| {
                body.generation = generation;
                body.inbox = Inbox::new(ALICE_ORIGIN, service.service_key());
            })
            .unwrap();
        service.deliver_identity(&doc).unwrap();
        service
    };
    let rotate = |service: &ScriptedDispatch, epoch| {
        let doc = w.alice.sign_next(|body| body.data_epoch = epoch).unwrap();
        service.deliver_identity(&doc).unwrap();
    };
    let middle = move_to(w.alice.dispatch(), 2, [74; 32]);
    for seller in [&mut shop, &mut other] {
        seller.app_mut().refresh_identity().await.unwrap();
        seller.app_mut().follow_provider().await.unwrap();
    }
    rotate(&middle, 2);
    store_bundle_at(&w.alice, &middle, other.app_id(), other.app().cert(), 1);
    shop.app_mut().refresh_identity().await.unwrap();
    receive_and_send(&mut other).await;
    receive_and_send(&mut other).await;
    other.app_mut().invite(&recipient).await.unwrap();
    other
        .publish_list_to(recipient, offered("lno1other"))
        .await
        .unwrap();
    let opaque = other
        .app()
        .record_key(&target(&other, &recipient, 2))
        .unwrap();
    let issued = other.app().shared_record(&opaque).await.unwrap().unwrap();
    let counter = ListPublicationRecord::read(issued.content.value().unwrap()).unwrap();
    assert_eq!(
        (counter.publisher, counter.generation, counter.counter),
        (other.app_id(), 2, 1)
    );

    let latest = move_to(&middle, 3, [75; 32]);
    shop.app_mut().refresh_identity().await.unwrap();
    shop.app_mut().follow_provider().await.unwrap();
    rotate(&latest, 3);
    store_bundle_at(&w.alice, &latest, publisher, shop.app().cert(), 3);
    let family = Collection::with_permanent_generations(
        "paykit.private_list_publications",
        "paykit_request",
        &["paykit_request"],
    );
    let mut observed = None;
    for _ in 0..3 {
        let read = receive_and_send(&mut shop).await;
        observed = shop
            .app_mut()
            .current_collection(&family, &read.report)
            .await
            .unwrap();
        if observed.is_some() {
            break;
        }
    }
    assert!(observed.unwrap().uncertain_keys.contains(&opaque));
    let held = shop.app().shared_record(&opaque).await.unwrap().unwrap();
    assert_eq!(
        held.content,
        RecordContent::Unreadable(Unopened::KeyNotHeld { data_epoch: 2 })
    );
    assert!(shop.app().scope_key(3, "paykit_request").is_some());
    w.clock.advance_ms(HOUR_MS);
    request_list(&mut wallet, &mut shop, publisher, Some(first)).await;
    receive_and_send(&mut shop).await;
    assert_eq!(published(&shop, &wallet).await, expected);

    // The missing key identifies the counter as another app's publication.
    store_bundle_at(&w.alice, &latest, publisher, shop.app().cert(), 1);
    for _ in 0..3 {
        receive_and_send(&mut shop).await;
    }
    expected[1].repeats += 1;
    assert_eq!(published(&shop, &wallet).await, expected);
}

#[tokio::test]
async fn test_publication_restored_answers_use_the_retained_request_and_current_sharing_choice() {
    use crate::common::{store, BOB_ORIGIN};
    use paykit_sdk::{AppScopes, PaykitConfig};
    use pubky_dispatch_core::records::Inbox;

    for (in_place, moved) in [(false, false), (true, false), (false, true), (true, true)] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let storage = store();
        let mut shop = w
            .join_with(
                &w.bob,
                "publisher",
                AppScopes::new().request().build().unwrap(),
                PaykitConfig::default(),
                storage.clone(),
            )
            .await;
        let app = shop.app_id();
        shop.app_mut().invite(&wallet.identity()).await.unwrap();
        shop.publish_list_to(wallet.identity(), offered("lno1old"))
            .await
            .unwrap();
        let old = published(&shop, &wallet).await[0].version;
        w.clock.advance_ms(31 * 86_400_000);
        shop.publish_list_to(wallet.identity(), offered("lno1current"))
            .await
            .unwrap();
        let before = shop.backup().await.unwrap();
        request_list(&mut wallet, &mut shop, app, Some(old)).await;
        let answered = published(&shop, &wallet).await.last().unwrap().version;
        assert_eq!(answered.counter(), 3);
        if moved {
            let changed = w.bob.dispatch().change_key_into([74; 32]);
            w.router.add_dispatch(BOB_ORIGIN, &changed);
            let current = w
                .bob
                .sign_next(|body| {
                    body.generation = 2;
                    body.inbox = Inbox::new(BOB_ORIGIN, changed.service_key());
                })
                .unwrap();
            changed.deliver_identity(&current).unwrap();
        }
        drop(shop);

        let destination = if in_place { storage } else { store() };
        let mut shop = Paykit::restore(
            w.env(&w.bob, destination),
            PaykitConfig::default(),
            &before,
            w.rail.clone(),
            w.timer(),
        )
        .await
        .unwrap();
        if moved {
            shop.app_mut().refresh_identity().await.unwrap();
            shop.app_mut().follow_provider().await.unwrap();
        }
        receive_and_send(&mut shop).await;
        let withdrawals = published(&shop, &wallet).await;
        assert!(withdrawals.last().unwrap().withdrawn);
        request_list(&mut wallet, &mut shop, app, Some(old)).await;
        assert_eq!(published(&shop, &wallet).await, withdrawals);
        shop.publish_list_to(wallet.identity(), offered("lno1chosen"))
            .await
            .unwrap();
        let fresh = published(&shop, &wallet).await;
        assert_eq!(
            fresh.last().unwrap().version,
            if moved {
                paykit_lib::ListVersion::new(2, 2).unwrap()
            } else {
                paykit_lib::ListVersion::new(1, 5).unwrap()
            }
        );
        request_list(&mut wallet, &mut shop, app, Some(old)).await;
        assert_eq!(published(&shop, &wallet).await, fresh);
        w.clock.advance_ms(3_600_000);
        request_list(&mut wallet, &mut shop, app, Some(old)).await;
        let mut expected = fresh;
        if in_place {
            expected.last_mut().unwrap().repeats += 1;
        }
        assert_eq!(
            published(&shop, &wallet).await,
            expected,
            "in-place={in_place}, moved={moved}"
        );
    }
}

#[tokio::test]
async fn test_publication_replaces_an_undelivered_withdrawal_only_when_due() {
    use crate::common::{store, HOUR_MS};
    use paykit_sdk::{AppScopes, PaykitConfig};
    use pubky_dispatch_client::app::{AppEvent, Delivery};

    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let storage = store();
    let mut shop = w
        .join_with(
            &w.bob,
            "shop",
            AppScopes::new().request().build().unwrap(),
            PaykitConfig::default(),
            storage.clone(),
        )
        .await;
    let publisher = shop.app_id();
    let payer = w.alice_id();
    shop.app_mut().invite(&payer).await.unwrap();
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    shop.publish_list_to(payer, offered("lno1original"))
        .await
        .unwrap();
    wallet.receive(None).await.unwrap();
    let pay = || UnrequestedPayment::new(w.bob_id(), btc("0.001"));
    assert!(matches!(
        wallet.pay_without_request(pay()).await.outcome.unwrap(),
        PayOutcome::Paid { .. }
    ));
    let at = target(&shop, &payer, shop.app().own_identity().generation());
    let key = shop.app().record_key(&at).unwrap();
    shop.app_mut().hold_queued(&payer).await.unwrap();
    shop.withdraw_list_from(payer).await.unwrap();
    let held = shop.app().shared_record(&key).await.unwrap().unwrap();
    let empty = ListPublicationRecord::read(held.content.value().unwrap()).unwrap();
    assert_eq!(empty.counter, 2);
    assert!(matches!(
        shop.app().delivery(&empty.msg_id).await.unwrap(),
        Some(Delivery::Queued { .. })
    ));
    assert!(shop
        .app_mut()
        .withdraw_message("paykit", &empty.msg_id)
        .await
        .unwrap());
    shop.app_mut().release_queued(&payer).await.unwrap();
    let report = receive_and_send(&mut shop).await;
    assert!(report.report.events.iter().any(|event| matches!(event,
        AppEvent::MessageUndelivered { msg_id, resend: false, .. } if msg_id == &empty.msg_id)));
    drop(shop);
    let mut shop = Paykit::load(
        w.env(&w.bob, storage),
        PaykitConfig::default(),
        publisher,
        w.rail.clone(),
        w.timer(),
    )
    .await
    .unwrap();
    w.clock.advance_ms(HOUR_MS - 1);
    receive_and_send(&mut shop).await;
    assert_eq!(w.record_writes(&w.bob, &key), 2);
    w.clock.advance_ms(1);
    receive_and_send(&mut shop).await;
    let held = shop.app().shared_record(&key).await.unwrap().unwrap();
    let replacement = ListPublicationRecord::read(held.content.value().unwrap()).unwrap();
    assert_eq!(
        replacement.counter, 3,
        "a proven undelivered withdrawal needs a new reservation"
    );
    assert_ne!(replacement.msg_id, empty.msg_id);
    assert!(matches!(
        shop.app().delivery(&replacement.msg_id).await.unwrap(),
        Some(Delivery::Accepted { .. })
    ));
    wallet.receive(None).await.unwrap();
    assert!(matches!(
        wallet
            .pay_without_request(pay())
            .await
            .outcome
            .as_ref()
            .err()
            .and_then(|e| e.refusal()),
        Some(paykit_sdk::Refusal::NoDestination(_))
    ));
    w.clock.advance_ms(24 * HOUR_MS);
    receive_and_send(&mut shop).await;
    assert_eq!(w.record_writes(&w.bob, &key), 3);
}

pub(crate) async fn give_up_withdrawal(
    shop: &mut Paykit,
    payer: [u8; 32],
) -> ListPublicationRecord {
    shop.app_mut().hold_queued(&payer).await.unwrap();
    shop.withdraw_list_from(payer).await.unwrap();
    let target = target(shop, &payer, shop.app().own_identity().generation());
    let key = shop.app().record_key(&target).unwrap();
    let held = shop.app().shared_record(&key).await.unwrap().unwrap();
    let issue = ListPublicationRecord::read(held.content.value().unwrap()).unwrap();
    assert!(shop
        .app_mut()
        .withdraw_message("paykit", &issue.msg_id)
        .await
        .unwrap());
    shop.app_mut().release_queued(&payer).await.unwrap();
    issue
}

#[tokio::test]
async fn test_publication_reselecting_one_contact_retires_only_its_withdrawal_retry() {
    use crate::common::HOUR_MS;
    use paykit_lib::ListVersion;
    use paykit_sdk::AppScopes;

    let w = World::new();
    let alice = w.wallet("alice").await;
    let mut carol = w
        .join(&w.carol, "carol", AppScopes::new().pay().build().unwrap())
        .await;
    let mut shop = w
        .join(
            &w.bob,
            "shop",
            AppScopes::new()
                .request()
                .manage_contacts()
                .build()
                .unwrap(),
        )
        .await;
    carol.app_mut().invite(&shop.identity()).await.unwrap();
    for payer in [&alice, &carol] {
        let id = payer.identity();
        shop.app_mut().invite(&id).await.unwrap();
        shop.publish_list_to(id, offered("lno1current"))
            .await
            .unwrap();
        assert_eq!(published(&shop, payer).await[0].version.counter(), 1);
        assert_eq!(give_up_withdrawal(&mut shop, id).await.counter, 2);
    }
    receive_and_send(&mut shop).await;
    w.clock.advance_ms(HOUR_MS / 2);
    shop.publish_list_to(alice.identity(), offered("lno1current"))
        .await
        .unwrap();
    let reselected = published(&shop, &alice).await;
    assert_eq!(reselected.last().unwrap().version.counter(), 3);
    assert!(!reselected.last().unwrap().withdrawn);
    shop.app_mut()
        .remove_reply(&carol.identity())
        .await
        .unwrap();
    let before = shop.app_mut().allow_list().await.unwrap();
    assert!(!before
        .peers
        .iter()
        .any(|entry| entry.pubky == carol.identity()));
    let before_retry = published(&shop, &carol).await;
    assert_eq!(before_retry.len(), 1);
    assert_eq!(before_retry[0].version, ListVersion::new(1, 1).unwrap());
    assert!(!before_retry[0].withdrawn);
    w.clock.advance_ms(HOUR_MS / 2);
    receive_and_send(&mut shop).await;
    assert_eq!(published(&shop, &alice).await, reselected);
    let left = published(&shop, &carol).await;
    assert_eq!(left.len(), 2);
    assert_eq!(left[0], before_retry[0]);
    let withdrawal = &left[1];
    assert_eq!(withdrawal.version, ListVersion::new(1, 3).unwrap());
    assert!(withdrawal.withdrawn);
    assert_eq!(withdrawal.repeats, 0);
    assert!(matches!(
        shop.app().delivery(&withdrawal.id).await.unwrap(),
        Some(pubky_dispatch_client::app::Delivery::Accepted { .. })
    ));
    assert_eq!(shop.app_mut().allow_list().await.unwrap(), before);

    // A second withdrawal starts from its own issue, even after the old interval elapsed.
    let second = give_up_withdrawal(&mut shop, alice.identity()).await;
    assert_eq!(second.counter, 4);
    w.clock.advance_ms(HOUR_MS - 1);
    receive_and_send(&mut shop).await;
    assert_eq!(published(&shop, &alice).await, reselected);
    w.clock.advance_ms(1);
    receive_and_send(&mut shop).await;
    let latest = published(&shop, &alice).await;
    assert_eq!(latest.last().unwrap().version.counter(), 5);
    assert!(latest.last().unwrap().withdrawn);
    assert_eq!(published(&shop, &carol).await, left);

    let before_resend = shop.app_mut().allow_list().await.unwrap();
    assert_eq!(before_resend, before);
    assert!(matches!(
        shop.app_mut().resend(&withdrawal.id).await.unwrap(),
        pubky_dispatch_client::app::Delivery::Accepted { .. }
    ));
    let resent = published(&shop, &carol).await;
    assert_eq!(
        resent.last().unwrap(),
        &Published {
            repeats: 1,
            ..withdrawal.clone()
        }
    );
    assert_eq!(shop.app_mut().allow_list().await.unwrap(), before_resend);
}

#[tokio::test]
async fn test_publication_retry_waits_when_a_restored_publisher_already_withdrew_a_newer_list() {
    use crate::common::{store, HOUR_MS};
    use paykit_sdk::PaykitConfig;

    let w = World::new();
    let buyer = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let payer = buyer.identity();
    shop.app_mut().invite(&payer).await.unwrap();
    shop.publish_list_to(payer, offered("lno1original"))
        .await
        .unwrap();
    let empty = give_up_withdrawal(&mut shop, payer).await;
    receive_and_send(&mut shop).await;
    let saved = shop.backup().await.unwrap();
    let mut restored = Paykit::restore(
        w.env(&w.bob, store()),
        PaykitConfig::default(),
        &saved,
        w.rail.clone(),
        w.timer(),
    )
    .await
    .unwrap();
    receive_and_send(&mut restored).await;
    let key = shop
        .app()
        .record_key(&target(&shop, &payer, empty.generation))
        .unwrap();
    let issued = published(&restored, &buyer).await;
    assert_eq!(issued.last().unwrap().version.counter(), empty.counter + 1);
    assert!(issued.last().unwrap().withdrawn);
    assert_ne!(issued.last().unwrap().id, empty.msg_id);
    assert_eq!(w.record_writes(&w.bob, &key), 3);

    w.clock.advance_ms(HOUR_MS);
    shop.receive(None).await.unwrap();
    assert_eq!(w.record_writes(&w.bob, &key), 3);
    assert_eq!(
        published(&shop, &buyer)
            .await
            .last()
            .unwrap()
            .version
            .counter(),
        1
    );
}

#[tokio::test]
async fn test_publication_retry_after_a_move_requires_the_original_application() {
    use crate::common::{BOB_ORIGIN, HOUR_MS};
    use pubky_dispatch_core::ops::{Condition, OpKind};
    use pubky_dispatch_core::records::Inbox;

    let w = World::new();
    let buyer = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let payer = buyer.identity();
    shop.app_mut().invite(&payer).await.unwrap();
    shop.publish_list_to(payer, offered("lno1first"))
        .await
        .unwrap();
    let original = give_up_withdrawal(&mut shop, payer).await;
    receive_and_send(&mut shop).await;

    let next = w.bob.dispatch().change_key_into([74; 32]);
    w.router.add_dispatch(BOB_ORIGIN, &next);
    let moved = w
        .bob
        .sign_next(|doc| {
            doc.generation = 2;
            doc.inbox = Inbox::new(BOB_ORIGIN, next.service_key());
        })
        .unwrap();
    next.deliver_identity(&moved).unwrap();
    shop.app_mut().refresh_identity().await.unwrap();
    shop.app_mut().follow_provider().await.unwrap();
    let old = target(&shop, &payer, original.generation);
    let RecordApplication {
        record: held,
        application,
        ..
    } = shop
        .app_mut()
        .read_record_application(&old)
        .await
        .unwrap()
        .unwrap();
    let required = Condition::RecordCurrent {
        key: held.key,
        revision: application,
        deleted: false,
    };
    w.clock.advance_ms(HOUR_MS);
    receive_and_send(&mut shop).await;
    let lists = published(&shop, &buyer).await;
    let sent = lists.last().unwrap();
    assert_eq!(sent.version, paykit_lib::ListVersion::new(2, 1).unwrap());
    assert!(sent.withdrawn);
    assert_ne!(sent.id, original.msg_id);
    let new_key = shop.app().record_key(&target(&shop, &payer, 2)).unwrap();
    assert!(next.applied().iter().any(|op| {
        matches!(&op.body().kind, OpKind::RecordPut(put) if put.key == new_key)
            && op.body().conditions.contains(&required)
    }));
}

#[tokio::test]
async fn test_publication_withdrawal_retry_respects_a_newer_issue_in_an_intervening_generation() {
    for restored_withdraws in [false, true] {
        retry_after_two_moves(restored_withdraws).await;
    }
}

async fn retry_after_two_moves(restored_withdraws: bool) {
    use crate::common::{store, BOB_ORIGIN, HOUR_MS};
    use paykit_sdk::PaykitConfig;
    use pubky_dispatch_core::records::Inbox;

    let w = World::new();
    let buyer = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let payer = buyer.identity();
    shop.app_mut().invite(&payer).await.unwrap();
    shop.publish_list_to(payer, offered("lno1first"))
        .await
        .unwrap();
    assert_eq!(give_up_withdrawal(&mut shop, payer).await.counter, 2);
    receive_and_send(&mut shop).await;
    let saved = shop.backup().await.unwrap();

    let mut service = w.bob.dispatch().clone();
    for generation in 2..=3 {
        let next = service.change_key_into([70 + generation as u8; 32]);
        w.router.add_dispatch(BOB_ORIGIN, &next);
        let moved = w
            .bob
            .sign_next(|body| {
                body.generation = generation;
                body.inbox = Inbox::new(BOB_ORIGIN, next.service_key());
            })
            .unwrap();
        next.deliver_identity(&moved).unwrap();
        shop.app_mut().refresh_identity().await.unwrap();
        shop.app_mut().follow_provider().await.unwrap();
        if generation == 2 && restored_withdraws {
            let mut restored = Paykit::restore(
                w.env(&w.bob, store()),
                PaykitConfig::default(),
                &saved,
                w.rail.clone(),
                w.timer(),
            )
            .await
            .unwrap();
            receive_and_send(&mut restored).await;
            crate::common::share_keys(&mut shop, &restored).await;
            let issues = published(&restored, &buyer).await;
            let newer = issues.last().unwrap();
            assert_eq!(newer.version, paykit_lib::ListVersion::new(2, 1).unwrap());
            assert!(newer.withdrawn);
        }
        service = next;
    }
    w.clock.advance_ms(HOUR_MS);
    receive_and_send(&mut shop).await;
    receive_and_send(&mut shop).await;
    let current = target(&shop, &payer, 3);
    let read = shop.app_mut().read_record_fresh(&current).await.unwrap();
    let delivered = published(&shop, &buyer).await;
    if restored_withdraws {
        assert!(matches!(
            read,
            RecordRead::Kept {
                record: None,
                reason: KeptReason::NotFound
            }
        ));
        assert_eq!(delivered.len(), 1);
    } else {
        let RecordRead::Fresh(held) = read else {
            panic!("missing withdrawal after two moves: {read:?}")
        };
        let issue = ListPublicationRecord::read(held.content.value().unwrap()).unwrap();
        assert_eq!((issue.generation, issue.counter), (3, 1));
        assert_eq!(delivered.len(), 2);
        assert!(delivered[1].withdrawn);
        assert_eq!(
            (&issue.msg_id, issue.message_hash),
            (&delivered[1].id, delivered[1].hash)
        );
    }
}

#[tokio::test]
async fn test_publication_stops_retrying_when_its_only_older_offer_never_reached_the_payer() {
    for receive_before_withdrawal in [true, false] {
        let w = World::new();
        let buyer = w.wallet("wallet").await;
        let payer = buyer.identity();
        let mut shop = w.shop().await;
        shop.app_mut().invite(&payer).await.unwrap();
        shop.app_mut().hold_queued(&payer).await.unwrap();
        shop.publish_list_to(payer, offered("lno1never"))
            .await
            .unwrap();
        let key = shop.app().record_key(&target(&shop, &payer, 1)).unwrap();
        let held = shop.app().shared_record(&key).await.unwrap().unwrap();
        let first = ListPublicationRecord::read(held.content.value().unwrap()).unwrap();
        assert!(shop
            .app_mut()
            .withdraw_message("paykit", &first.msg_id)
            .await
            .unwrap());
        if receive_before_withdrawal {
            shop.receive(None).await.unwrap();
        }
        assert_eq!(give_up_withdrawal(&mut shop, payer).await.counter, 2);
        w.clock.advance_ms(crate::common::HOUR_MS);
        shop.receive(None).await.unwrap();
        assert_eq!(w.record_writes(&w.bob, &key), 2);
        assert!(published(&shop, &buyer).await.is_empty());
    }
}

#[tokio::test]
async fn test_publication_keeps_an_unknown_withdrawal_and_a_failed_resend_from_authorizing_another()
{
    use pubky_dispatch_client::app::AppEvent;
    use pubky_dispatch_client::testing::Fault;

    for accepted in [false, true] {
        let w = World::new();
        let mut buyer = w.wallet("wallet").await;
        let payer = buyer.identity();
        let mut shop = w.shop().await;
        shop.app_mut().invite(&payer).await.unwrap();
        shop.publish_list_to(payer, offered("lno1first"))
            .await
            .unwrap();
        if !accepted {
            w.alice.dispatch().fail_next(Fault::LoseAnswer {
                path: "/inbox".into(),
            });
        }
        shop.withdraw_list_from(payer).await.unwrap();
        let key = shop.app().record_key(&target(&shop, &payer, 1)).unwrap();
        let held = shop.app().shared_record(&key).await.unwrap().unwrap();
        let empty = ListPublicationRecord::read(held.content.value().unwrap()).unwrap();
        if accepted {
            shop.app_mut().hold_queued(&payer).await.unwrap();
            shop.app_mut().resend(&empty.msg_id).await.unwrap();
        }
        assert!(shop
            .app_mut()
            .withdraw_message("paykit", &empty.msg_id)
            .await
            .unwrap());
        let seen = shop.receive(None).await.unwrap();
        assert!(seen.report.events.iter().any(|event| match event {
            AppEvent::DeliveryUnknown { msg_id, .. } => !accepted && msg_id == &empty.msg_id,
            AppEvent::MessageUndelivered {
                msg_id,
                resend: true,
                ..
            } => accepted && msg_id == &empty.msg_id,
            _ => false,
        }));
        shop.app_mut().release_queued(&payer).await.unwrap();
        w.clock.advance_ms(2 * crate::common::HOUR_MS);
        shop.receive(None).await.unwrap();
        assert_eq!(w.record_writes(&w.bob, &key), 2);
        buyer.receive(None).await.unwrap();
        let pay = buyer
            .pay_without_request(UnrequestedPayment::new(w.bob_id(), btc("0.001")))
            .await;
        assert!(matches!(
            pay.outcome.as_ref().err().and_then(|e| e.refusal()),
            Some(paykit_sdk::Refusal::NoDestination(_))
        ));
    }
}

/// The shop's current list to `payer`, which `send` reserves while the payer's inbox
/// takes nothing, then the client gives up: its delivery is unknown. Returns the
/// publication and its record key.
pub(crate) async fn unknown_list(
    w: &World,
    shop: &mut Paykit,
    payer: [u8; 32],
    send: impl AsyncFnOnce(&mut Paykit),
) -> (ListPublicationRecord, [u8; 32]) {
    use pubky_dispatch_client::testing::Fault;
    w.alice.dispatch().fail_next(Fault::Unanswered {
        path: "/inbox".into(),
        after: 0,
    });
    send(shop).await;
    let key = shop.app().record_key(&target(shop, &payer, 1)).unwrap();
    let held = shop.app().shared_record(&key).await.unwrap().unwrap();
    let issue = ListPublicationRecord::read(held.content.value().unwrap()).unwrap();
    assert!(shop
        .app_mut()
        .withdraw_message("paykit", &issue.msg_id)
        .await
        .unwrap());
    (issue, key)
}

/// The list notices `shop` keeps, acknowledged or not (`nt/outgoing/`).
pub(crate) async fn list_notices(shop: &Paykit) -> Vec<Vec<u8>> {
    shop.app()
        .protocol_scan("paykit", b"nt/outgoing/")
        .await
        .unwrap()
        .into_iter()
        .map(|(key, _)| key)
        .collect()
}

#[tokio::test]
async fn test_publication_acknowledged_list_notice_goes_once_its_list_expires() {
    let w = World::new();
    let buyer = w.wallet("wallet").await;
    let payer = buyer.identity();
    let mut shop = w.shop().await;
    shop.app_mut().invite(&payer).await.unwrap();
    let (list, _) = unknown_list(&w, &mut shop, payer, async |shop| {
        shop.publish_list_to(payer, offered("lno1first"))
            .await
            .unwrap();
    })
    .await;
    shop.receive(None).await.unwrap();
    let notice = shop
        .notices()
        .await
        .unwrap()
        .into_iter()
        .find(|n| n.msg_id.as_deref() == Some(list.msg_id.as_str()))
        .unwrap();
    // Acknowledged, it is kept while the list's outcome matters, so it is raised once.
    shop.acknowledge_notice(&notice.id).await.unwrap();
    shop.receive(None).await.unwrap();
    assert_eq!(list_notices(&shop).await.len(), 1);
    // Once the list has expired, nothing it offered can be paid: the notice goes.
    w.clock
        .advance_ms(paykit_lib::bodies::PRIVATE_LIST_MAX_AGE_MS + crate::common::HOUR_MS);
    shop.receive(None).await.unwrap();
    assert!(list_notices(&shop).await.is_empty());
    assert!(shop.notices().await.unwrap().is_empty());
    drop(buyer);
}

/// The value of the refusal reporting a list of unknown delivery.
pub(crate) fn unknown_shown(error: paykit_sdk::PaykitError) -> paykit_sdk::UnknownListDelivery {
    match error.refusal() {
        Some(paykit_sdk::Refusal::ListDeliveryUnknown(shown)) => (**shown).clone(),
        _ => panic!("the call must report the unknown delivery: {error:?}"),
    }
}

/// Whether `buyer` can pay the shop now without a request.
pub(crate) async fn pays(w: &World, buyer: &mut Paykit) -> bool {
    let pay = buyer
        .pay_without_request(UnrequestedPayment::new(w.bob_id(), btc("0.001")))
        .await;
    match pay.outcome {
        Ok(PayOutcome::Paid { .. }) => true,
        Err(error)
            if matches!(
                error.refusal(),
                Some(
                    paykit_sdk::Refusal::NoDestination(_)
                        | paykit_sdk::Refusal::WaitingForList { .. }
                )
            ) =>
        {
            false
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn test_publication_reports_an_unknown_withdrawal_and_sends_another_only_once_confirmed() {
    use paykit_sdk::{NoticeKind, Refusal, UserConfirmed};
    use pubky_dispatch_client::clock::Clock;

    let w = World::new();
    let mut buyer = w.wallet("wallet").await;
    let payer = buyer.identity();
    let storage = crate::common::store();
    let mut shop = w
        .join_with(
            &w.bob,
            "shop",
            paykit_sdk::AppScopes::new().request().build().unwrap(),
            paykit_sdk::PaykitConfig::default(),
            std::sync::Arc::clone(&storage),
        )
        .await;
    shop.app_mut().invite(&payer).await.unwrap();
    shop.publish_list_to(payer, offered("lno1first"))
        .await
        .unwrap();
    buyer.receive(None).await.unwrap();
    let (empty, key) = unknown_list(&w, &mut shop, payer, async |shop| {
        shop.withdraw_list_from(payer).await.unwrap();
    })
    .await;
    shop.receive(None).await.unwrap();
    let notices = shop.notices().await.unwrap();
    let notice = notices
        .iter()
        .find(|n| n.kind == NoticeKind::ListDeliveryUnknown)
        .unwrap();
    assert_eq!(notice.counterparty, Some(payer));
    assert_eq!(notice.msg_id.as_deref(), Some(empty.msg_id.as_str()));
    assert_eq!(notice.message_hash, Some(empty.message_hash));

    let shown = unknown_shown(shop.withdraw_list_from(payer).await.unwrap_err());
    assert_eq!(
        (shown.recipient(), shown.version(), shown.withdrawal()),
        (payer, paykit_sdk::ListVersion::new(1, 2).unwrap(), true)
    );
    assert_eq!(shown.msg_id(), empty.msg_id);
    assert!(shown
        .payable_until_ms()
        .is_some_and(|end| end > w.clock.now_ms()));
    // The payer never got the withdrawal: it still pays the earlier list.
    buyer.receive(None).await.unwrap();
    assert!(pays(&w, &mut buyer).await);

    // No receive, retry interval or acknowledgement sends a replacement on its own.
    shop.acknowledge_notice(&notice.id).await.unwrap();
    w.clock.advance_ms(2 * crate::common::HOUR_MS);
    shop.receive(None).await.unwrap();
    assert_eq!(w.record_writes(&w.bob, &key), 2);
    // The outcome stays unknown across a restart.
    let app_id = shop.app_id();
    drop(shop);
    let mut shop = w
        .load_on_clock(&w.bob, storage, app_id, std::sync::Arc::clone(&w.clock))
        .await;
    shop.receive(None).await.unwrap();
    assert!(shop.notices().await.unwrap().is_empty());
    assert_eq!(
        unknown_shown(shop.withdraw_list_from(payer).await.unwrap_err()),
        shown
    );
    assert_eq!(w.record_writes(&w.bob, &key), 2);

    shop.send_list_again(&shown, UserConfirmed::new())
        .await
        .unwrap();
    assert_eq!(w.record_writes(&w.bob, &key), 3);
    let held = shop.app().shared_record(&key).await.unwrap().unwrap();
    let again = ListPublicationRecord::read(held.content.value().unwrap()).unwrap();
    assert_eq!(again.counter, 3);
    // One confirmation sends one list.
    shop.send_list_again(&shown, UserConfirmed::new())
        .await
        .unwrap();
    shop.withdraw_list_from(payer).await.unwrap();
    assert_eq!(w.record_writes(&w.bob, &key), 3);
    buyer.receive(None).await.unwrap();
    assert!(!pays(&w, &mut buyer).await);
    assert!(!matches!(
        shop.withdraw_list_from(payer)
            .await
            .err()
            .and_then(|e| e.refusal().cloned()),
        Some(Refusal::ListDeliveryUnknown(_))
    ));
}

#[tokio::test]
async fn test_publication_refuses_an_earlier_unknown_delivery_shown_again() {
    use paykit_sdk::UserConfirmed;

    let w = World::new();
    let buyer = w.wallet("wallet").await;
    let payer = buyer.identity();
    let mut shop = w.shop().await;
    shop.app_mut().invite(&payer).await.unwrap();
    shop.publish_list_to(payer, offered("lno1first"))
        .await
        .unwrap();
    let (_, key) = unknown_list(&w, &mut shop, payer, async |shop| {
        shop.withdraw_list_from(payer).await.unwrap();
    })
    .await;
    shop.receive(None).await.unwrap();
    let first = unknown_shown(shop.withdraw_list_from(payer).await.unwrap_err());
    // The confirmed withdrawal's delivery ends unknown as well.
    unknown_list(&w, &mut shop, payer, async |shop| {
        shop.send_list_again(&first, UserConfirmed::new())
            .await
            .unwrap();
    })
    .await;
    shop.receive(None).await.unwrap();
    let second = unknown_shown(shop.withdraw_list_from(payer).await.unwrap_err());
    assert_eq!(
        second.version(),
        paykit_sdk::ListVersion::new(1, 3).unwrap()
    );
    let writes = w.record_writes(&w.bob, &key);
    // The earlier value, kept by the host, confirms nothing now: the current one is shown.
    let refused = shop
        .send_list_again(&first, UserConfirmed::new())
        .await
        .unwrap_err();
    assert_eq!(unknown_shown(refused), second);
    assert_eq!(w.record_writes(&w.bob, &key), writes);
    drop(buyer);
}

#[tokio::test]
async fn test_publication_takes_a_counterparty_chosen_again_over_a_confirmed_withdrawal() {
    use paykit_sdk::UserConfirmed;

    let w = World::new();
    let mut buyer = w.wallet("wallet").await;
    let payer = buyer.identity();
    let mut shop = w.shop().await;
    shop.app_mut().invite(&payer).await.unwrap();
    shop.publish_list_to(payer, offered("lno1first"))
        .await
        .unwrap();
    let (_, key) = unknown_list(&w, &mut shop, payer, async |shop| {
        shop.withdraw_list_from(payer).await.unwrap();
    })
    .await;
    // Taken from the pending duty, before any receive.
    let shown = unknown_shown(shop.withdraw_list_from(payer).await.unwrap_err());
    shop.publish_list_to(payer, offered("lno1first"))
        .await
        .unwrap();
    assert_eq!(w.record_writes(&w.bob, &key), 3);
    // The list chosen again supersedes the unknown withdrawal: nothing more is sent.
    shop.send_list_again(&shown, UserConfirmed::new())
        .await
        .unwrap();
    assert_eq!(w.record_writes(&w.bob, &key), 3);
    buyer.receive(None).await.unwrap();
    assert!(pays(&w, &mut buyer).await);
}

#[tokio::test]
async fn test_publication_reports_an_unknown_nonempty_list_and_sends_it_again_once_confirmed() {
    use paykit_sdk::{NoticeKind, UserConfirmed};

    let w = World::new();
    let mut buyer = w.wallet("wallet").await;
    let payer = buyer.identity();
    let mut shop = w.shop().await;
    shop.app_mut().invite(&payer).await.unwrap();
    let (list, key) = unknown_list(&w, &mut shop, payer, async |shop| {
        shop.publish_list_to(payer, offered("lno1first"))
            .await
            .unwrap();
    })
    .await;
    shop.receive(None).await.unwrap();
    assert!(shop.notices().await.unwrap().iter().any(|n| {
        n.kind == NoticeKind::ListDeliveryUnknown
            && n.msg_id.as_deref() == Some(list.msg_id.as_str())
    }));
    let shown = unknown_shown(
        shop.publish_list_to(payer, offered("lno1first"))
            .await
            .unwrap_err(),
    );
    assert!(!shown.withdrawal());
    assert_eq!(shown.version(), paykit_sdk::ListVersion::new(1, 1).unwrap());
    assert_eq!(w.record_writes(&w.bob, &key), 1);
    buyer.receive(None).await.unwrap();
    assert!(!pays(&w, &mut buyer).await);
    shop.send_list_again(&shown, UserConfirmed::new())
        .await
        .unwrap();
    assert_eq!(w.record_writes(&w.bob, &key), 2);
    shop.publish_list_to(payer, offered("lno1first"))
        .await
        .unwrap();
    buyer.receive(None).await.unwrap();
    assert!(pays(&w, &mut buyer).await);
}

#[tokio::test]
async fn test_publication_empty_endpoints_are_refused() {
    let w = World::new();
    let mut buyer = w.wallet("wallet").await;
    let payer = buyer.identity();
    let mut shop = w.shop().await;
    shop.app_mut().invite(&payer).await.unwrap();
    let key = shop.app().record_key(&target(&shop, &payer, 1)).unwrap();
    // An empty set is no share, for a counterparty not chosen or chosen: withdraw instead
    // (Paykit spec 8.4, "Withdrawing a list").
    for chosen in [false, true] {
        let refused = shop
            .publish_list_to(payer, std::collections::BTreeMap::new())
            .await
            .unwrap_err();
        assert!(
            matches!(refused.refusal(), Some(paykit_sdk::Refusal::Usage(_))),
            "{refused:?}"
        );
        assert_eq!(w.record_writes(&w.bob, &key), usize::from(chosen));
        if !chosen {
            shop.publish_list_to(payer, offered("lno1first"))
                .await
                .unwrap();
        }
    }
    buyer.receive(None).await.unwrap();
    assert!(pays(&w, &mut buyer).await);
}

#[tokio::test]
async fn test_publication_keeps_a_confirmation_until_a_receive_sends_its_list() {
    use paykit_sdk::{AppScopes, PaykitConfig, Refusal, UserConfirmed};

    let w = World::new();
    let mut buyer = w.wallet("wallet").await;
    let payer = buyer.identity();
    let mut shop = w
        .join_with(
            &w.bob,
            "shop",
            AppScopes::new()
                .request()
                .manage_contacts()
                .build()
                .unwrap(),
            PaykitConfig::default(),
            crate::common::store(),
        )
        .await;
    shop.app_mut().invite(&payer).await.unwrap();
    shop.receive(None).await.unwrap();
    let (_, key) = unknown_list(&w, &mut shop, payer, async |shop| {
        shop.publish_list_to(payer, offered("lno1first"))
            .await
            .unwrap();
    })
    .await;
    let shown = unknown_shown(
        shop.publish_list_to(payer, offered("lno1first"))
            .await
            .unwrap_err(),
    );
    // Sends to the counterparty are held: the confirmed list can't be reserved, before
    // any batch exists, and the confirmation is kept.
    shop.block(&payer).await.unwrap();
    let refused = shop
        .send_list_again(&shown, UserConfirmed::new())
        .await
        .unwrap_err();
    assert!(
        matches!(
            refused.refusal(),
            Some(Refusal::HeldForUser(
                paykit_sdk::HeldForUserReason::CounterpartyBlocked(_)
            ))
        ),
        "{refused:?}"
    );
    assert_eq!(w.record_writes(&w.bob, &key), 1);
    assert_eq!(shop.lists_waiting_to_send_again().await.unwrap(), [payer]);
    shop.unblock(&payer).await.unwrap();
    shop.receive(None).await.unwrap();
    assert_eq!(w.record_writes(&w.bob, &key), 2);
    assert!(shop.lists_waiting_to_send_again().await.unwrap().is_empty());
    shop.publish_list_to(payer, offered("lno1first"))
        .await
        .unwrap();
    buyer.receive(None).await.unwrap();
    assert!(pays(&w, &mut buyer).await);
}

#[tokio::test]
async fn test_publication_change_undone_before_it_went_sends_nothing_over_an_unknown_list() {
    use paykit_sdk::{AppScopes, PaykitConfig};

    let w = World::new();
    let buyer = w.wallet("wallet").await;
    let payer = buyer.identity();
    let mut shop = w
        .join_with(
            &w.bob,
            "shop",
            AppScopes::new()
                .request()
                .manage_contacts()
                .build()
                .unwrap(),
            PaykitConfig::default(),
            crate::common::store(),
        )
        .await;
    shop.app_mut().invite(&payer).await.unwrap();
    shop.receive(None).await.unwrap();
    let (_, key) = unknown_list(&w, &mut shop, payer, async |shop| {
        shop.publish_list_to(payer, offered("lno1first"))
            .await
            .unwrap();
    })
    .await;
    let shown = unknown_shown(
        shop.publish_list_to(payer, offered("lno1first"))
            .await
            .unwrap_err(),
    );
    // While sends are held a change is reserved for no one; undoing it leaves the same list.
    shop.block(&payer).await.unwrap();
    for offer in ["lno1second", "lno1first"] {
        shop.publish_list_to(payer, offered(offer))
            .await
            .unwrap_err();
    }
    shop.unblock(&payer).await.unwrap();
    shop.receive(None).await.unwrap();
    assert_eq!(w.record_writes(&w.bob, &key), 1);
    assert_eq!(
        unknown_shown(
            shop.publish_list_to(payer, offered("lno1first"))
                .await
                .unwrap_err()
        ),
        shown
    );
}

/// Inject a list request from alice's wallet to `shop`, naming `held`.
pub(crate) fn ask_shop(w: &World, shop: &Paykit, held: Option<paykit_sdk::ListVersion>) {
    let body = paykit_lib::bodies::PrivatePaymentListRequest {
        held_version: held,
        app_id: Some(shop.app_id()),
    }
    .to_body()
    .unwrap();
    w.inject(
        &w.alice,
        "wallet",
        &w.bob,
        &[shop.app_id()],
        paykit_lib::Kind::PrivatePaymentListRequest.as_str(),
        Vec::new(),
        body,
    );
}

#[tokio::test]
async fn test_publication_answers_past_their_bounds_issue_nothing_over_a_given_up_version() {
    let w = World::new();
    let buyer = w.wallet("wallet").await;
    let payer = buyer.identity();
    let mut shop = w.shop().await;
    shop.app_mut().invite(&payer).await.unwrap();
    shop.publish_list_to(payer, offered("lno1first"))
        .await
        .unwrap();
    let key = shop.app().record_key(&target(&shop, &payer, 1)).unwrap();
    // Four requests naming the newest version each get a newer one: the daily bound.
    for counter in 1..=4 {
        ask_shop(
            &w,
            &shop,
            Some(paykit_sdk::ListVersion::new(1, counter).unwrap()),
        );
        shop.receive(None).await.unwrap();
        assert_eq!(w.record_writes(&w.bob, &key), counter as usize + 1);
    }
    let (_, _) = unknown_list(&w, &mut shop, payer, async |shop| {
        shop.publish_list_to(payer, offered("lno1second"))
            .await
            .unwrap();
    })
    .await;
    shop.receive(None).await.unwrap();
    assert_eq!(w.record_writes(&w.bob, &key), 6);
    // A request naming a version already answered gets the newest sent again, nothing newly
    // issued; that one was given up, so nothing goes.
    ask_shop(&w, &shop, Some(paykit_sdk::ListVersion::new(1, 5).unwrap()));
    shop.receive(None).await.unwrap();
    shop.receive(None).await.unwrap();
    assert_eq!(w.record_writes(&w.bob, &key), 6);
    let shown = unknown_shown(
        shop.publish_list_to(payer, offered("lno1second"))
            .await
            .unwrap_err(),
    );
    assert_eq!(shown.version(), paykit_sdk::ListVersion::new(1, 6).unwrap());
}

#[tokio::test]
async fn test_publication_notice_of_a_version_superseded_while_its_batch_waited_goes() {
    use pubky_dispatch_client::testing::Fault;

    let w = World::new();
    let buyer = w.wallet("wallet").await;
    let payer = buyer.identity();
    let mut shop = w.shop().await;
    shop.app_mut().invite(&payer).await.unwrap();
    w.alice.dispatch().fail_next(Fault::Unanswered {
        path: "/inbox".into(),
        after: 0,
    });
    shop.publish_list_to(payer, offered("lno1first"))
        .await
        .unwrap();
    let key = shop.app().record_key(&target(&shop, &payer, 1)).unwrap();
    let held = shop.app().shared_record(&key).await.unwrap().unwrap();
    let first = ListPublicationRecord::read(held.content.value().unwrap()).unwrap();
    // The change's batch waits unanswered while the first version is given up.
    w.bob.dispatch().fail_next(Fault::Unanswered {
        path: "/ops".into(),
        after: 0,
    });
    let _ = shop.publish_list_to(payer, offered("lno1second")).await;
    assert!(shop
        .app_mut()
        .withdraw_message("paykit", &first.msg_id)
        .await
        .unwrap());
    for _ in 0..3 {
        let _ = shop.receive(None).await;
    }
    assert_eq!(w.record_writes(&w.bob, &key), 2);
    assert!(!shop
        .notices()
        .await
        .unwrap()
        .iter()
        .any(|n| n.kind == paykit_sdk::NoticeKind::ListDeliveryUnknown));
}

#[tokio::test]
async fn test_publication_answers_a_list_request_over_a_list_of_unknown_delivery() {
    for expired in [false, true] {
        let w = World::new();
        let mut buyer = w.wallet("wallet").await;
        let payer = buyer.identity();
        let mut shop = w.shop().await;
        shop.app_mut().invite(&payer).await.unwrap();
        let (_, key) = unknown_list(&w, &mut shop, payer, async |shop| {
            shop.publish_list_to(payer, offered("lno1first"))
                .await
                .unwrap();
        })
        .await;
        shop.receive(None).await.unwrap();
        if expired {
            w.clock
                .advance_ms(paykit_lib::bodies::PRIVATE_LIST_MAX_AGE_MS + crate::common::HOUR_MS);
        }
        // The payer has no list: paying asks for one, and the answer is a newer version.
        buyer.receive(None).await.unwrap();
        assert!(!pays(&w, &mut buyer).await, "expired {expired}");
        shop.receive(None).await.unwrap();
        assert_eq!(w.record_writes(&w.bob, &key), 2, "expired {expired}");
        // The answer superseded the list of unknown delivery: its notice is gone.
        assert!(!shop
            .notices()
            .await
            .unwrap()
            .iter()
            .any(|n| n.kind == paykit_sdk::NoticeKind::ListDeliveryUnknown));
        shop.publish_list_to(payer, offered("lno1first"))
            .await
            .unwrap();
        buyer.receive(None).await.unwrap();
        assert!(pays(&w, &mut buyer).await, "expired {expired}");
    }
}

#[tokio::test]
async fn test_publication_confirmed_withdrawal_builds_on_a_counter_another_installation_advanced() {
    use paykit_sdk::UserConfirmed;

    let w = World::new();
    let (wallet, mut shop, mut second, _) = contemporaneous_publishers(&w).await;
    let payer = wallet.identity();
    let (_, key) = unknown_list(&w, &mut shop, payer, async |shop| {
        shop.withdraw_list_from(payer).await.unwrap();
    })
    .await;
    let shown = unknown_shown(shop.withdraw_list_from(payer).await.unwrap_err());
    assert_eq!(shown.version(), paykit_sdk::ListVersion::new(1, 3).unwrap());
    second.receive(None).await.unwrap();
    second
        .publish_list_to(payer, offered("lno1third"))
        .await
        .unwrap();
    shop.receive(None).await.unwrap();
    shop.send_list_again(&shown, UserConfirmed::new())
        .await
        .unwrap();
    let held = shop.app().shared_record(&key).await.unwrap().unwrap();
    let issue = ListPublicationRecord::read(held.content.value().unwrap()).unwrap();
    assert_eq!(issue.counter, 5);
    let sent = published(&shop, &wallet).await;
    assert!(sent.last().unwrap().withdrawn);
    assert_eq!(sent.last().unwrap().version.counter(), 5);
}

#[tokio::test]
async fn test_publication_confirmed_withdrawal_after_two_moves_starts_the_current_generation() {
    use crate::common::BOB_ORIGIN;
    use paykit_sdk::UserConfirmed;
    use pubky_dispatch_core::records::Inbox;

    let w = World::new();
    let buyer = w.wallet("wallet").await;
    let payer = buyer.identity();
    let mut shop = w.shop().await;
    shop.app_mut().invite(&payer).await.unwrap();
    shop.publish_list_to(payer, offered("lno1first"))
        .await
        .unwrap();
    unknown_list(&w, &mut shop, payer, async |shop| {
        shop.withdraw_list_from(payer).await.unwrap();
    })
    .await;
    shop.receive(None).await.unwrap();
    let shown = unknown_shown(shop.withdraw_list_from(payer).await.unwrap_err());
    let mut service = w.bob.dispatch().clone();
    for generation in 2..=3 {
        let next = service.change_key_into([80 + generation as u8; 32]);
        w.router.add_dispatch(BOB_ORIGIN, &next);
        let moved = w
            .bob
            .sign_next(|body| {
                body.generation = generation;
                body.inbox = Inbox::new(BOB_ORIGIN, next.service_key());
            })
            .unwrap();
        next.deliver_identity(&moved).unwrap();
        shop.app_mut().refresh_identity().await.unwrap();
        shop.app_mut().follow_provider().await.unwrap();
        service = next;
    }
    shop.receive(None).await.unwrap();
    shop.send_list_again(&shown, UserConfirmed::new())
        .await
        .unwrap();
    let current = target(&shop, &payer, 3);
    let key = shop.app().record_key(&current).unwrap();
    let held = shop.app().shared_record(&key).await.unwrap().unwrap();
    let issue = ListPublicationRecord::read(held.content.value().unwrap()).unwrap();
    assert_eq!((issue.generation, issue.counter), (3, 1));
    let sent = published(&shop, &buyer).await;
    assert!(sent.last().unwrap().withdrawn);
}

#[tokio::test]
async fn test_publication_stops_reporting_an_unknown_withdrawal_once_nothing_is_payable() {
    let w = World::new();
    let buyer = w.wallet("wallet").await;
    let payer = buyer.identity();
    let mut shop = w.shop().await;
    shop.app_mut().invite(&payer).await.unwrap();
    shop.publish_list_to(payer, offered("lno1first"))
        .await
        .unwrap();
    unknown_list(&w, &mut shop, payer, async |shop| {
        shop.withdraw_list_from(payer).await.unwrap();
    })
    .await;
    shop.receive(None).await.unwrap();
    unknown_shown(shop.withdraw_list_from(payer).await.unwrap_err());
    // Past the earlier list's expiry nothing withdrawn can be paid any more.
    w.clock
        .advance_ms(paykit_lib::bodies::PRIVATE_LIST_MAX_AGE_MS + crate::common::HOUR_MS);
    shop.receive(None).await.unwrap();
    shop.withdraw_list_from(payer).await.unwrap();
}

#[tokio::test]
async fn test_publication_takes_only_a_proof_naming_its_own_unknown_list_as_its_arrival() {
    use pubky_dispatch_client::testing::Fault;

    let w = World::new();
    let buyer = w.wallet("wallet").await;
    let payer = buyer.identity();
    // The shop reads and edits its lists, so it can block the payer.
    let mut shop = w
        .join_with(
            &w.bob,
            "shop",
            paykit_sdk::AppScopes::new()
                .request()
                .manage_contacts()
                .build()
                .unwrap(),
            paykit_sdk::PaykitConfig::default(),
            crate::common::store(),
        )
        .await;
    shop.app_mut().invite(&payer).await.unwrap();
    shop.receive(None).await.unwrap();
    w.alice.dispatch().fail_next(Fault::LoseAnswer {
        path: "/inbox".into(),
    });
    shop.publish_list_to(payer, offered("lno1first"))
        .await
        .unwrap();
    let key = shop.app().record_key(&target(&shop, &payer, 1)).unwrap();
    let held = shop.app().shared_record(&key).await.unwrap().unwrap();
    let list = ListPublicationRecord::read(held.content.value().unwrap()).unwrap();
    assert!(shop
        .app_mut()
        .withdraw_message("paykit", &list.msg_id)
        .await
        .unwrap());
    shop.receive(None).await.unwrap();
    let shown = unknown_shown(
        shop.publish_list_to(payer, offered("lno1first"))
            .await
            .unwrap_err(),
    );
    let shop_app = shop.app_id();
    let proof = |app: [u8; 16], version: Option<paykit_sdk::ListVersion>| {
        let attempt = paykit_lib::AttemptId::generate().unwrap();
        let body = paykit_lib::bodies::PaymentProof {
            attempt_id: attempt,
            billing_period: None,
            payment_endpoint_identifier: crate::common::endpoint("btc-lightning-bolt12"),
            payment_app_id: app,
            list_version: version,
            amount: Some(btc("0.001")),
            allowance_id: None,
            label: None,
            payment_reference: None,
            // Each proof its own settlement, so none is placed on another's record.
            proof: serde_json::json!({ "rail": "fake", "tx": attempt.to_text() })
                .as_object()
                .cloned()
                .unwrap(),
        }
        .to_body(0)
        .unwrap();
        w.inject(
            &w.alice,
            "wallet",
            &w.bob,
            &[shop_app],
            "paykit.payment_proof",
            Vec::new(),
            body,
        );
    };
    // A proof naming no version, another version, or that version of another app's list
    // shows nothing of this list.
    for (app, version) in [
        (shop_app, None),
        (
            shop.app_id(),
            Some(paykit_sdk::ListVersion::new(1, 2).unwrap()),
        ),
        ([9; 16], Some(shown.version())),
    ] {
        proof(app, version);
        w.clock.advance_ms(1);
        shop.receive(None).await.unwrap();
        assert_eq!(
            unknown_shown(
                shop.publish_list_to(payer, offered("lno1first"))
                    .await
                    .unwrap_err()
            ),
            shown,
            "{app:?} {version:?}"
        );
    }
    // Nor does one from a sender whose message is dropped as never processed: blocked,
    // its proof isn't taken, so it shows nothing either.
    shop.block(&payer).await.unwrap();
    proof(shop_app, Some(shown.version()));
    w.clock.advance_ms(1);
    shop.receive(None).await.unwrap();
    assert_eq!(list_notices(&shop).await.len(), 1);
    shop.unblock(&payer).await.unwrap();
    shop.receive(None).await.unwrap();
    assert_eq!(list_notices(&shop).await.len(), 1);
    // One naming this app's list at that version does.
    w.clock.advance_ms(1);
    proof(shop_app, Some(shown.version()));
    shop.receive(None).await.unwrap();
    shop.publish_list_to(payer, offered("lno1first"))
        .await
        .unwrap();
    assert_eq!(w.record_writes(&w.bob, &key), 1);
    drop(buyer);
}

#[tokio::test]
async fn test_publication_takes_a_proof_paid_from_the_unknown_list_as_its_arrival() {
    use pubky_dispatch_client::testing::Fault;

    let w = World::new();
    let mut buyer = w.wallet("wallet").await;
    let payer = buyer.identity();
    let mut shop = w.shop().await;
    shop.app_mut().invite(&payer).await.unwrap();
    // The inbox takes the list but its answer is lost: the payer holds it, and the shop
    // can't tell.
    w.alice.dispatch().fail_next(Fault::LoseAnswer {
        path: "/inbox".into(),
    });
    shop.publish_list_to(payer, offered("lno1first"))
        .await
        .unwrap();
    let key = shop.app().record_key(&target(&shop, &payer, 1)).unwrap();
    let held = shop.app().shared_record(&key).await.unwrap().unwrap();
    let list = ListPublicationRecord::read(held.content.value().unwrap()).unwrap();
    assert!(shop
        .app_mut()
        .withdraw_message("paykit", &list.msg_id)
        .await
        .unwrap());
    shop.receive(None).await.unwrap();
    let shown = unknown_shown(
        shop.publish_list_to(payer, offered("lno1first"))
            .await
            .unwrap_err(),
    );
    assert!(!shown.withdrawal());
    // The buyer pays from that list; its proof names the version it paid from.
    buyer.receive(None).await.unwrap();
    assert!(pays(&w, &mut buyer).await);
    shop.receive(None).await.unwrap();
    // It arrived: nothing is left of unknown outcome, nothing is sent in its place, and its
    // notice is gone.
    shop.publish_list_to(payer, offered("lno1first"))
        .await
        .unwrap();
    assert_eq!(w.record_writes(&w.bob, &key), 1);
    assert!(list_notices(&shop).await.is_empty());
}

#[tokio::test]
async fn test_publication_takes_a_list_request_naming_the_unknown_withdrawal_as_its_arrival() {
    use pubky_dispatch_client::testing::Fault;

    let w = World::new();
    let mut buyer = w.wallet("wallet").await;
    let payer = buyer.identity();
    let mut shop = w.shop().await;
    shop.app_mut().invite(&payer).await.unwrap();
    shop.publish_list_to(payer, offered("lno1first"))
        .await
        .unwrap();
    // The inbox takes the withdrawal but its answer is lost: the payer holds it.
    w.alice.dispatch().fail_next(Fault::LoseAnswer {
        path: "/inbox".into(),
    });
    shop.withdraw_list_from(payer).await.unwrap();
    let key = shop.app().record_key(&target(&shop, &payer, 1)).unwrap();
    let held = shop.app().shared_record(&key).await.unwrap().unwrap();
    let empty = ListPublicationRecord::read(held.content.value().unwrap()).unwrap();
    assert!(shop
        .app_mut()
        .withdraw_message("paykit", &empty.msg_id)
        .await
        .unwrap());
    shop.receive(None).await.unwrap();
    let shown = unknown_shown(shop.withdraw_list_from(payer).await.unwrap_err());
    buyer.receive(None).await.unwrap();
    assert!(!pays(&w, &mut buyer).await);
    // A request naming that version but no app may name another app's counter: no evidence.
    let untargeted = paykit_lib::bodies::PrivatePaymentListRequest {
        held_version: Some(shown.version()),
        app_id: None,
    }
    .to_body()
    .unwrap();
    w.inject(
        &w.alice,
        "wallet",
        &w.bob,
        &[shop.app_id()],
        paykit_lib::Kind::PrivatePaymentListRequest.as_str(),
        Vec::new(),
        untargeted,
    );
    shop.receive(None).await.unwrap();
    assert_eq!(
        unknown_shown(shop.withdraw_list_from(payer).await.unwrap_err()),
        shown
    );
    // Its list request names the withdrawal's version: it arrived.
    let body = paykit_lib::bodies::PrivatePaymentListRequest {
        held_version: Some(shown.version()),
        app_id: Some(shop.app_id()),
    }
    .to_body()
    .unwrap();
    w.inject(
        &w.alice,
        "wallet",
        &w.bob,
        &[shop.app_id()],
        paykit_lib::Kind::PrivatePaymentListRequest.as_str(),
        Vec::new(),
        body,
    );
    shop.receive(None).await.unwrap();
    shop.withdraw_list_from(payer).await.unwrap();
    assert_eq!(w.record_writes(&w.bob, &key), 2);
}

/// The shop `shop`, holding `paykit_request` and `paykit_contacts` on `store`: it reads the
/// lists, so it can block the payer.
pub(crate) async fn contacts_shop(
    w: &World,
    store: std::sync::Arc<dyn pubky_dispatch_client::store::StateStore>,
) -> Paykit {
    w.join_with(
        &w.bob,
        "shop",
        paykit_sdk::AppScopes::new()
            .request()
            .manage_contacts()
            .build()
            .unwrap(),
        paykit_sdk::PaykitConfig::default(),
        store,
    )
    .await
}

/// Alice's wallet's proof of a payment without a request to the shop app `shop`, of the fake
/// rail's settlement `tx`, naming `version` of that app's list. Returns its `msg_id`.
pub(crate) fn proof_naming(
    w: &World,
    shop: [u8; 16],
    version: Option<paykit_sdk::ListVersion>,
    tx: &str,
) -> String {
    proof_naming_at(w, w.bob.dispatch(), shop, version, tx)
}

/// [`proof_naming`], accepted by `service`, which holds bob's inbox now.
pub(crate) fn proof_naming_at(
    w: &World,
    service: &pubky_dispatch_client::testing::ScriptedDispatch,
    shop: [u8; 16],
    version: Option<paykit_sdk::ListVersion>,
    tx: &str,
) -> String {
    proof_on(w, service, shop, "btc-lightning-bolt12", version, tx)
}

/// [`proof_naming_at`] of a payment at the endpoint `on`.
pub(crate) fn proof_on(
    w: &World,
    service: &pubky_dispatch_client::testing::ScriptedDispatch,
    shop: [u8; 16],
    on: &str,
    version: Option<paykit_sdk::ListVersion>,
    tx: &str,
) -> String {
    let paid = paykit_lib::bodies::PaymentProof {
        attempt_id: paykit_lib::AttemptId::generate().unwrap(),
        billing_period: None,
        payment_endpoint_identifier: crate::common::endpoint(on),
        payment_app_id: shop,
        list_version: version,
        amount: Some(btc("0.001")),
        allowance_id: None,
        label: None,
        payment_reference: None,
        proof: serde_json::json!({ "rail": "fake", "tx": tx })
            .as_object()
            .cloned()
            .unwrap(),
    };
    w.confirm_proof(&paid);
    let body = paid.to_body(0).unwrap();
    sent_by_wallet(w, service, shop, "paykit.payment_proof", Vec::new(), body)
}

/// A message of `kind` with `refs` and `body`, signed by alice's wallet for bob's `shop` and accepted by
/// `service`, which holds bob's inbox now.
pub(crate) fn sent_by_wallet(
    w: &World,
    service: &pubky_dispatch_client::testing::ScriptedDispatch,
    shop: [u8; 16],
    kind: &str,
    refs: Vec<[u8; 32]>,
    body: serde_json::Map<String, serde_json::Value>,
) -> String {
    let signed = w.sign_as(&w.alice, "wallet", &w.bob, kind, refs, body);
    let wallet = w.alice.identity().app_keys("wallet").app_id_bytes();
    let cert = w.alice.dispatch().app(&wallet).cert.unwrap();
    service
        .send_plaintext(w.alice_id(), &cert, &signed, &[shop])
        .unwrap();
    pubky_dispatch_core::message::Message::parse(signed.json(), &[])
        .unwrap()
        .msg_id
}

/// The shop's payee record of the payment without a request settled by the fake rail's `tx`.
fn settlement_record(tx: &str) -> RecordTarget {
    let collection = paykit_lib::collections::Collection::PayeeActivity;
    RecordTarget::new(
        Collection::new(collection.name(), collection.policy(None)),
        &natural_key::payee_payment_record(
            &crate::common::endpoint("btc-lightning-bolt12"),
            format!("fake:{tx}").as_bytes(),
        ),
    )
}

/// Whether the shop's record `target` holds the message `msg_id`.
async fn record_holds(shop: &Paykit, target: &RecordTarget, msg_id: &str) -> bool {
    let key = shop.app().record_key(target).unwrap();
    let held = shop.app().shared_record(&key).await.unwrap().unwrap();
    String::from_utf8_lossy(held.content.value().unwrap()).contains(msg_id)
}

#[tokio::test]
async fn test_publication_proof_naming_an_unknown_withdrawal_leaves_it_unknown() {
    let w = World::new();
    let buyer = w.wallet("wallet").await;
    let payer = buyer.identity();
    let mut shop = contacts_shop(&w, crate::common::store()).await;
    shop.app_mut().invite(&payer).await.unwrap();
    shop.receive(None).await.unwrap();
    shop.publish_list_to(payer, offered("lno1first"))
        .await
        .unwrap();
    let (_, key) = unknown_list(&w, &mut shop, payer, async |shop| {
        shop.withdraw_list_from(payer).await.unwrap();
    })
    .await;
    shop.receive(None).await.unwrap();
    let shown = unknown_shown(shop.withdraw_list_from(payer).await.unwrap_err());
    assert!(shown.withdrawal());
    // Nothing is paid from an empty list, and a payer holding the list before it can name
    // the next counter without having it: the proof shows nothing (Paykit spec 9).
    w.clock.advance_ms(1);
    proof_naming(&w, shop.app_id(), Some(shown.version()), "t1");
    shop.receive(None).await.unwrap();
    assert_eq!(
        unknown_shown(shop.withdraw_list_from(payer).await.unwrap_err()),
        shown
    );
    assert_eq!(list_notices(&shop).await.len(), 1);
    assert_eq!(w.record_writes(&w.bob, &key), 2);
}

/// Bob's shop, on a store showing no seen marks, holds an unknown list to alice; another of
/// bob's apps then writes the shop's record of alice's settlement `t1` with a value that
/// doesn't read. Returns the shop, the list shown and its record key.
async fn unknown_list_over_an_unread_settlement(
    w: &World,
) -> (Paykit, paykit_sdk::UnknownListDelivery, [u8; 32]) {
    use pubky_dispatch_client::app::OpBatch;

    let seen = std::sync::Arc::new(crate::outcome_record::NoSeenMarks::default());
    let base = std::sync::Arc::clone(&seen)
        as std::sync::Arc<dyn pubky_dispatch_client::store::StateStore>;
    let payer = w.alice_id();
    let mut shop = w
        .join_with(
            &w.bob,
            "shop",
            paykit_sdk::AppScopes::new().request().build().unwrap(),
            paykit_sdk::PaykitConfig::default(),
            base,
        )
        .await;
    let mut seller_wallet = w
        .join(
            &w.bob,
            "seller-wallet",
            paykit_sdk::AppScopes::new().request().build().unwrap(),
        )
        .await;
    shop.app_mut().invite(&payer).await.unwrap();
    let (_, key) = unknown_list(w, &mut shop, payer, async |shop| {
        shop.publish_list_to(payer, offered("lno1first"))
            .await
            .unwrap();
    })
    .await;
    shop.receive(None).await.unwrap();
    let shown = unknown_shown(
        shop.publish_list_to(payer, offered("lno1first"))
            .await
            .unwrap_err(),
    );
    proof_naming(w, shop.app_id(), None, "t1");
    shop.receive(None).await.unwrap();
    seen.armed.store(true, std::sync::atomic::Ordering::SeqCst);
    seller_wallet.receive(None).await.unwrap();
    let op = seller_wallet
        .app_mut()
        .record_op(
            &settlement_record("t1"),
            Some(crate::outcome_record::INVALID),
            Vec::new(),
        )
        .await
        .unwrap();
    seller_wallet
        .app_mut()
        .submit_batch(OpBatch::for_protocol("paykit").entry(op))
        .await
        .unwrap();
    shop.receive(None).await.unwrap();
    let record = shop.app().record_key(&settlement_record("t1")).unwrap();
    let held = shop.app().shared_record(&record).await.unwrap().unwrap();
    assert_eq!(held.content.value(), Some(crate::outcome_record::INVALID));
    (shop, shown, key)
}

/// The replies `shop` keeps before their record (`pr/`).
async fn kept_replies(shop: &Paykit) -> usize {
    shop.app()
        .protocol_scan("paykit", b"pr/")
        .await
        .unwrap()
        .len()
}

#[tokio::test]
async fn test_publication_proof_kept_over_an_unread_settlement_record_settles_the_unknown_list() {
    let w = World::new();
    let buyer = w.wallet("wallet").await;
    let payer = buyer.identity();
    let (mut shop, shown, key) = unknown_list_over_an_unread_settlement(&w).await;
    // The record can't show its counterparty: the proof is kept as a reply before its
    // record, and kept, it shows the list version it was paid from (Paykit spec 8.1, 9).
    w.clock.advance_ms(1);
    proof_naming(&w, shop.app_id(), Some(shown.version()), "t1");
    shop.receive(None).await.unwrap();
    assert_eq!(kept_replies(&shop).await, 1);
    shop.publish_list_to(payer, offered("lno1first"))
        .await
        .unwrap();
    assert_eq!(w.record_writes(&w.bob, &key), 1);
    assert!(list_notices(&shop).await.is_empty());
}

#[tokio::test]
async fn test_publication_proof_dropped_to_make_room_leaves_the_list_unknown() {
    use pubky_dispatch_client::clock::Clock;

    let w = World::new();
    let buyer = w.wallet("wallet").await;
    let payer = buyer.identity();
    let (mut shop, shown, key) = unknown_list_over_an_unread_settlement(&w).await;
    // Alice's kept replies reach their bound, all accepted after her proof: the proof,
    // accepted earliest, is the one dropped, as never processed (Paykit spec 8.1).
    let at = w.clock.now_ms() + 1;
    w.clock.set_ms(at + 10);
    for i in 0..paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER {
        w.inject(
            &w.alice,
            "wallet",
            &w.bob,
            &[shop.app_id()],
            "paykit.payment_request_acceptance",
            vec![[u8::try_from(i).unwrap(); 32]],
            serde_json::Map::new(),
        );
    }
    w.clock.set_ms(at);
    let dropped = proof_naming(&w, shop.app_id(), Some(shown.version()), "t1");
    w.clock.set_ms(at + 20);
    shop.receive(None).await.unwrap();
    assert_eq!(
        kept_replies(&shop).await,
        paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER
    );
    let kept = shop
        .app()
        .protocol_scan("paykit", b"pr/")
        .await
        .unwrap()
        .into_iter()
        .any(|(at, _)| String::from_utf8_lossy(&at).contains(&dropped));
    assert!(!kept);
    // Dropped, it shows nothing of the list.
    assert_eq!(
        unknown_shown(
            shop.publish_list_to(payer, offered("lno1first"))
                .await
                .unwrap_err()
        ),
        shown
    );
    assert_eq!(list_notices(&shop).await.len(), 1);
    assert_eq!(w.record_writes(&w.bob, &key), 1);
}

/// The shop's list to alice ends unknown, and her proof of settlement `t1`, naming no list
/// version, opens the shop's record of it. Returns the shop, the list shown and its key.
async fn unknown_list_after_a_settlement(
    w: &World,
    payer: [u8; 32],
) -> (Paykit, paykit_sdk::UnknownListDelivery, [u8; 32]) {
    let mut shop = contacts_shop(w, crate::common::store()).await;
    shop.app_mut().invite(&payer).await.unwrap();
    shop.receive(None).await.unwrap();
    let (_, key) = unknown_list(w, &mut shop, payer, async |shop| {
        shop.publish_list_to(payer, offered("lno1first"))
            .await
            .unwrap();
    })
    .await;
    shop.receive(None).await.unwrap();
    let shown = unknown_shown(
        shop.publish_list_to(payer, offered("lno1first"))
            .await
            .unwrap_err(),
    );
    proof_naming(w, shop.app_id(), None, "t1");
    shop.receive(None).await.unwrap();
    (shop, shown, key)
}

#[tokio::test]
async fn test_publication_blocked_proof_of_a_held_settlement_leaves_the_list_unknown() {
    let w = World::new();
    let buyer = w.wallet("wallet").await;
    let payer = buyer.identity();
    let (mut shop, shown, key) = unknown_list_after_a_settlement(&w, payer).await;
    // A blocked payer's proof of a settlement the shop holds updates that record, but its
    // sender isn't admitted: it shows nothing of the list (Paykit spec 8.1, 9).
    shop.block(&payer).await.unwrap();
    w.clock.advance_ms(1);
    let again = proof_naming(&w, shop.app_id(), Some(shown.version()), "t1");
    shop.receive(None).await.unwrap();
    assert!(record_holds(&shop, &settlement_record("t1"), &again).await);
    assert_eq!(list_notices(&shop).await.len(), 1);
    shop.unblock(&payer).await.unwrap();
    shop.receive(None).await.unwrap();
    assert_eq!(
        unknown_shown(
            shop.publish_list_to(payer, offered("lno1first"))
                .await
                .unwrap_err()
        ),
        shown
    );
    assert_eq!(w.record_writes(&w.bob, &key), 1);
}

#[tokio::test]
async fn test_publication_proof_of_a_held_settlement_while_the_lists_are_unknown_leaves_the_list_unknown(
) {
    let w = World::new();
    let buyer = w.wallet("wallet").await;
    let payer = buyer.identity();
    let (mut shop, shown, key) = unknown_list_after_a_settlement(&w, payer).await;
    // The due read of the lists fails: whether the payer is blocked isn't known, so its
    // proof updating the held record shows nothing of the list (Paykit spec 8.1, 9).
    w.clock.advance_ms(paykit_sdk::LISTS_REFRESH_MS);
    w.bob
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Error {
            path: "/allow".into(),
            code: pubky_dispatch_core::http::ErrorCode::Unavailable,
            current: serde_json::Value::Null,
        });
    let again = proof_naming(&w, shop.app_id(), Some(shown.version()), "t1");
    shop.receive(None).await.unwrap();
    assert!(shop
        .app()
        .protocol_get("paykit", b"lr")
        .await
        .unwrap()
        .is_none());
    assert!(record_holds(&shop, &settlement_record("t1"), &again).await);
    shop.receive(None).await.unwrap();
    assert!(shop
        .app()
        .protocol_get("paykit", b"lr")
        .await
        .unwrap()
        .is_some());
    assert_eq!(
        unknown_shown(
            shop.publish_list_to(payer, offered("lno1first"))
                .await
                .unwrap_err()
        ),
        shown
    );
    assert_eq!(list_notices(&shop).await.len(), 1);
    assert_eq!(w.record_writes(&w.bob, &key), 1);
}

/// The shop's list to the payer ends unknown, the user confirms sending it again while
/// sends to the payer are held, and the confirmation waits. Returns the shop, the list
/// shown and its record key.
async fn confirmed_while_blocked(
    w: &World,
    payer: [u8; 32],
) -> (Paykit, paykit_sdk::UnknownListDelivery, [u8; 32]) {
    use paykit_sdk::{Refusal, UserConfirmed};

    let mut shop = contacts_shop(w, crate::common::store()).await;
    shop.app_mut().invite(&payer).await.unwrap();
    shop.receive(None).await.unwrap();
    let (_, key) = unknown_list(w, &mut shop, payer, async |shop| {
        shop.publish_list_to(payer, offered("lno1first"))
            .await
            .unwrap();
    })
    .await;
    let shown = unknown_shown(
        shop.publish_list_to(payer, offered("lno1first"))
            .await
            .unwrap_err(),
    );
    shop.block(&payer).await.unwrap();
    let refused = shop
        .send_list_again(&shown, UserConfirmed::new())
        .await
        .unwrap_err();
    assert!(
        matches!(
            refused.refusal(),
            Some(Refusal::HeldForUser(
                paykit_sdk::HeldForUserReason::CounterpartyBlocked(_)
            ))
        ),
        "{refused:?}"
    );
    assert_eq!(shop.lists_waiting_to_send_again().await.unwrap(), [payer]);
    (shop, shown, key)
}

#[tokio::test]
async fn test_publication_waiting_confirmation_leaves_the_list_once_the_earlier_list_arrived() {
    let w = World::new();
    let buyer = w.wallet("wallet").await;
    let payer = buyer.identity();
    let (mut shop, shown, _) = confirmed_while_blocked(&w, payer).await;
    shop.unblock(&payer).await.unwrap();
    // The payer's list request names the earlier version: it arrived, so nothing waits to
    // be sent again, before any publication runs (Paykit spec 9).
    w.clock.advance_ms(1);
    ask_shop(&w, &shop, Some(shown.version()));
    shop.app_mut().receive_and_look_up(None).await.unwrap();
    assert!(shop.lists_waiting_to_send_again().await.unwrap().is_empty());
    shop.receive(None).await.unwrap();
    assert!(shop.lists_waiting_to_send_again().await.unwrap().is_empty());
    shop.publish_list_to(payer, offered("lno1first"))
        .await
        .unwrap();
}

#[tokio::test]
async fn test_publication_waiting_confirmation_leaves_the_list_once_the_list_changes() {
    let w = World::new();
    let buyer = w.wallet("wallet").await;
    let payer = buyer.identity();
    let (mut shop, _, _) = confirmed_while_blocked(&w, payer).await;
    assert_eq!(shop.lists_waiting_to_send_again().await.unwrap(), [payer]);
    // New endpoints: the next publication sends the changed list instead, so the
    // confirmation no longer waits.
    shop.publish_list_to(payer, offered("lno1changed"))
        .await
        .unwrap_err();
    assert!(shop.lists_waiting_to_send_again().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_publication_unknown_list_of_a_changed_set_asks_for_no_confirmation() {
    use paykit_sdk::UserConfirmed;

    let w = World::new();
    let mut buyer = w.wallet("wallet").await;
    let payer = buyer.identity();
    let mut shop = contacts_shop(&w, crate::common::store()).await;
    shop.app_mut().invite(&payer).await.unwrap();
    receive_and_send(&mut shop).await;
    w.alice
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Unanswered {
            path: "/inbox".into(),
            after: 0,
        });
    shop.publish_list_to(payer, offered("lno1first"))
        .await
        .unwrap();
    let key = shop.app().record_key(&target(&shop, &payer, 1)).unwrap();
    let held = shop.app().shared_record(&key).await.unwrap().unwrap();
    let issue = ListPublicationRecord::read(held.content.value().unwrap()).unwrap();
    // The host changes the set while the payer is blocked, then the client gives up the
    // first list: the changed one goes in its place without the user (Paykit spec 8.4,
    // "Publishing"), so nothing is asked.
    shop.block(&payer).await.unwrap();
    shop.publish_list_to(payer, offered("lno1second"))
        .await
        .unwrap_err();
    assert!(shop
        .app_mut()
        .withdraw_message("paykit", &issue.msg_id)
        .await
        .unwrap());
    receive_and_send(&mut shop).await;
    assert!(list_notices(&shop).await.is_empty());
    // With the first set back, its delivery is the current one's, and is shown.
    let shown = unknown_shown(
        shop.publish_list_to(payer, offered("lno1first"))
            .await
            .unwrap_err(),
    );
    // Changed again, a confirmation of the list shown is not kept for a later set.
    shop.publish_list_to(payer, offered("lno1second"))
        .await
        .unwrap_err();
    shop.send_list_again(&shown, UserConfirmed::new())
        .await
        .unwrap_err();
    assert_eq!(
        unknown_shown(
            shop.publish_list_to(payer, offered("lno1first"))
                .await
                .unwrap_err()
        ),
        shown
    );
    assert!(shop.lists_waiting_to_send_again().await.unwrap().is_empty());
    shop.publish_list_to(payer, offered("lno1second"))
        .await
        .unwrap_err();
    shop.unblock(&payer).await.unwrap();
    receive_and_send(&mut shop).await;
    assert_eq!(w.record_writes(&w.bob, &key), 2);
    buyer.receive(None).await.unwrap();
    assert!(pays(&w, &mut buyer).await);
}

#[tokio::test]
async fn test_publication_waiting_confirmation_stays_after_the_earlier_list_expired() {
    let w = World::new();
    let buyer = w.wallet("wallet").await;
    let payer = buyer.identity();
    let (mut shop, _, key) = confirmed_while_blocked(&w, payer).await;
    // Nothing can be paid from the earlier list any more, but the user's confirmation is
    // still kept, and still sent once it can be.
    w.clock
        .advance_ms(paykit_lib::bodies::PRIVATE_LIST_MAX_AGE_MS + crate::common::HOUR_MS);
    shop.receive(None).await.unwrap();
    assert_eq!(shop.lists_waiting_to_send_again().await.unwrap(), [payer]);
    shop.unblock(&payer).await.unwrap();
    shop.receive(None).await.unwrap();
    assert_eq!(w.record_writes(&w.bob, &key), 2);
    assert!(shop.lists_waiting_to_send_again().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_publication_to_the_own_identity_is_a_usage_error() {
    // A publishing app chooses a counterparty: its own identity is not one, which the
    // caller fixes, and nothing waits for it (Paykit spec 8.4).
    let w = World::new();
    let mut shop = w.shop().await;
    let refused = shop
        .publish_list_to(w.bob_id(), offered("lno1own"))
        .await
        .unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(paykit_sdk::Refusal::Usage(_))),
        "{refused:?}"
    );
}

#[tokio::test]
async fn test_publication_without_the_request_scope_names_the_scope() {
    // Only an app holding `paykit_request` publishes a list (Paykit spec 8.4).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let refused = wallet
        .publish_list_to(w.bob_id(), offered("lno1wallet"))
        .await
        .unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(paykit_sdk::Refusal::ScopeMissing(scope)) if scope == "paykit_request"),
        "{refused:?}"
    );
}

/// How alice's standing reads in bob's shop when her payment without a request arrives
/// ([`proof_with_no_stated_payer`]).
#[derive(Clone, Copy, Debug, PartialEq)]
enum Standing {
    Admitted,
    Blocked,
    Flagged,
    ListsUnknown,
}

/// Bob's shop, whose payment method declares that it can't state who paid, publishes a list
/// to alice whose arrival it can't tell; alice pays from it without a request, and the
/// shop receives her proof with her standing as `standing`. Returns whether the proof was
/// taken as the list's arrival, after checking that nothing is kept of the proof: no
/// record, kept reply, stored entry, receipt or notice (Paykit spec 8.4, "Who paid").
async fn proof_with_no_stated_payer(standing: Standing) -> bool {
    use pubky_dispatch_client::testing::Fault;
    use std::sync::Arc;

    let w = World::new();
    w.rail.declare_no_payer(true);
    let mut buyer = w.wallet("wallet").await;
    let payer = buyer.identity();
    let lists = Arc::new(crate::common::ListsStore::default());
    let mut shop = w
        .join_with(
            &w.bob,
            "shop",
            paykit_sdk::AppScopes::new()
                .request()
                .manage_contacts()
                .build()
                .unwrap(),
            paykit_sdk::PaykitConfig::default(),
            Arc::clone(&lists) as Arc<dyn pubky_dispatch_client::store::StateStore>,
        )
        .await;
    shop.app_mut().invite(&payer).await.unwrap();
    w.alice.dispatch().fail_next(Fault::LoseAnswer {
        path: "/inbox".into(),
    });
    shop.publish_list_to(payer, offered("lno1first"))
        .await
        .unwrap();
    let key = shop.app().record_key(&target(&shop, &payer, 1)).unwrap();
    let held = shop.app().shared_record(&key).await.unwrap().unwrap();
    let list = ListPublicationRecord::read(held.content.value().unwrap()).unwrap();
    assert!(shop
        .app_mut()
        .withdraw_message("paykit", &list.msg_id)
        .await
        .unwrap());
    shop.receive(None).await.unwrap();
    unknown_shown(
        shop.publish_list_to(payer, offered("lno1first"))
            .await
            .unwrap_err(),
    );
    buyer.receive(None).await.unwrap();
    assert!(pays(&w, &mut buyer).await);
    match standing {
        Standing::Admitted => {}
        Standing::Blocked => shop.block(&payer).await.unwrap(),
        Standing::Flagged => lists.flag(&payer),
        Standing::ListsUnknown => lists.lists_unknown(true),
    }
    let notices = shop.notices().await.unwrap();
    // The proof is delivered and processed in this receive, so what follows checks what was
    // kept of it, not a proof still unread.
    let received = shop.receive(None).await.unwrap();
    assert!(
        received.report.events.iter().any(|event| matches!(
            event,
            pubky_dispatch_client::app::AppEvent::MessageReceived { kind, sender, .. }
                if kind == "paykit.payment_proof" && *sender == payer
        )),
        "{standing:?}: {:?}",
        received.report.events
    );
    for prefix in ["pr/", "se/", "rc/", "ob/", "hw/"] {
        let kept = shop.app().protocol_scan("paykit", prefix.as_bytes()).await;
        assert!(kept.unwrap().is_empty(), "{standing:?}: {prefix}");
    }
    assert!(shop
        .app()
        .records_of(paykit_lib::collections::Collection::PayeeActivity.name())
        .await
        .unwrap()
        .is_empty());
    assert!(shop.waiting_proofs().await.unwrap().is_empty());
    assert!(shop.retained_payee_receipts().await.unwrap().is_empty());
    // No notice is raised: only the list's own may go.
    let after = shop.notices().await.unwrap();
    assert!(
        after.iter().all(|n| notices.contains(n)),
        "{standing:?}: {after:?}"
    );
    list_notices(&shop).await.is_empty()
}

#[tokio::test]
async fn test_publication_proof_with_no_stated_payer_keeps_nothing_but_shows_the_arrival() {
    // A method that doesn't state who paid leaves the payer unknown: nothing is kept of the
    // proof. Its sender admitted under a known copy of the lists, the list version it names
    // still shows that the list arrived (Paykit spec 8.4, "Who paid"; 9).
    assert!(proof_with_no_stated_payer(Standing::Admitted).await);
}

#[tokio::test]
async fn test_publication_proof_with_no_stated_payer_from_a_held_sender_shows_nothing() {
    // Its sender blocked or flagged, or the copy of the lists not known, the proof kept
    // nothing of shows nothing either (Paykit spec 8.4, "Who paid"; 9).
    for standing in [Standing::Blocked, Standing::Flagged, Standing::ListsUnknown] {
        assert!(!proof_with_no_stated_payer(standing).await, "{standing:?}");
    }
}

/// Bob's shop with alice's and carol's wallets, each chosen with a list of its own:
/// `lno1alice` and `lno1carol`, received by both.
pub(crate) async fn two_recipients(
    w: &World,
    storage: std::sync::Arc<dyn pubky_dispatch_client::store::StateStore>,
) -> (Paykit, Paykit, Paykit) {
    use paykit_sdk::{AppScopes, PaykitConfig};
    let mut alice = w.wallet("wallet").await;
    let mut carol = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    carol.app_mut().invite(&w.bob_id()).await.unwrap();
    let mut shop = w
        .join_with(
            &w.bob,
            "shop",
            AppScopes::new().request().build().unwrap(),
            PaykitConfig::default(),
            storage,
        )
        .await;
    for (to, offer) in [(w.alice_id(), "lno1alice"), (w.carol_id(), "lno1carol")] {
        shop.app_mut().invite(&to).await.unwrap();
        shop.publish_list_to(to, offered(offer)).await.unwrap();
    }
    alice.receive(None).await.unwrap();
    carol.receive(None).await.unwrap();
    (shop, alice, carol)
}

/// Each Private Payment List `shop` signed to `to` and the recipient's inbox accepted, by
/// version, with its payloads.
pub(crate) async fn lists_signed_to(
    shop: &Paykit,
    to: &[u8; 32],
) -> Vec<(paykit_lib::ListVersion, Vec<String>)> {
    assert_lists_tried(shop, to).await;
    let mut lists = Vec::new();
    for sent in shop.app().sent_to(to, 0, u64::MAX).await.unwrap() {
        if sent.kind != paykit_lib::Kind::PrivatePaymentList.as_str() {
            continue;
        }
        let signed = pubky_dispatch_core::message::Message::parse(
            sent.plaintext.json(),
            paykit_lib::kinds::OPAQUE_MEMBERS,
        )
        .unwrap();
        let list = paykit_lib::bodies::PrivatePaymentList::from_body(&signed.body).unwrap();
        let payloads = list
            .payment_endpoints
            .values()
            .map(|endpoint| endpoint.payload.as_str().to_owned())
            .collect();
        lists.push((list.version, payloads));
    }
    lists.sort_by_key(|(version, ..)| *version);
    lists
}

/// The publishing state `shop` keeps for `recipient`: its choice and its reservation.
async fn recipient_state(shop: &Paykit, recipient: &[u8; 32]) -> Vec<Option<Vec<u8>>> {
    let mut state = Vec::new();
    for family in ["lrec/", "lres/"] {
        let key = format!("{family}{}", pubky_dispatch_core::enc::b64(recipient));
        state.push(
            shop.app()
                .protocol_get("paykit", key.as_bytes())
                .await
                .unwrap(),
        );
    }
    state
}

pub(crate) fn version(counter: u64) -> paykit_lib::ListVersion {
    paykit_lib::ListVersion::new(1, counter).unwrap()
}

#[tokio::test]
async fn test_publication_changes_only_the_recipient_whose_endpoints_change() {
    let w = World::new();
    let (mut shop, _, _) = two_recipients(&w, crate::common::store()).await;
    let (alice, carol) = (w.alice_id(), w.carol_id());
    let alice_key = shop.app().record_key(&target(&shop, &alice, 1)).unwrap();
    let carol_key = shop.app().record_key(&target(&shop, &carol, 1)).unwrap();
    let carol_before = recipient_state(&shop, &carol).await;
    let carol_lists = lists_signed_to(&shop, &carol).await;
    shop.publish_list_to(alice, offered("lno1alice2"))
        .await
        .unwrap();
    // Alice's version moves; carol's counter, record, answers and delivery state don't
    // (Paykit spec 8.4, 8.4.1).
    assert_eq!(w.record_writes(&w.bob, &alice_key), 2);
    assert_eq!(w.record_writes(&w.bob, &carol_key), 1);
    assert_eq!(recipient_state(&shop, &carol).await, carol_before);
    assert_eq!(lists_signed_to(&shop, &carol).await, carol_lists);
    assert_eq!(
        lists_signed_to(&shop, &alice).await,
        [
            (version(1), vec!["lno1alice".to_owned()]),
            (version(2), vec!["lno1alice2".to_owned()]),
        ]
    );
    // The same set again is cheap and sends nothing: no reservation, no list.
    let alice_before = recipient_state(&shop, &alice).await;
    let requests = w.router.log().len();
    shop.publish_list_to(alice, offered("lno1alice2"))
        .await
        .unwrap();
    assert_eq!(w.router.log().len() - requests, UNCHANGED_CALL_REQUESTS);
    assert_eq!(w.record_writes(&w.bob, &alice_key), 2);
    assert_eq!(lists_signed_to(&shop, &alice).await.len(), 2);
    assert_eq!(recipient_state(&shop, &alice).await, alice_before);
}

/// The Dispatch requests a repeat of an unchanged set makes: none.
const UNCHANGED_CALL_REQUESTS: usize = 0;

#[tokio::test]
async fn test_publication_never_sends_one_recipients_endpoints_to_another() {
    let w = World::new();
    let (mut shop, mut alice_wallet, _) = two_recipients(&w, crate::common::store()).await;
    let (alice, carol) = (w.alice_id(), w.carol_id());
    // A list to alice queued and held, then changed while carol holds another set.
    shop.app_mut().hold_queued(&alice).await.unwrap();
    shop.publish_list_to(alice, offered("lno1queued"))
        .await
        .unwrap();
    shop.publish_list_to(alice, offered("lno1newest"))
        .await
        .unwrap();
    shop.app_mut().release_queued(&alice).await.unwrap();
    shop.receive(None).await.unwrap();
    shop.flush().await.unwrap();
    // Whatever was signed to each carries only that recipient's own payloads, and of
    // alice's, only the newest set reached her inbox (Paykit spec 8.4).
    let to_alice = lists_signed_to(&shop, &alice).await;
    let to_carol = lists_signed_to(&shop, &carol).await;
    for (_, payloads) in &to_alice {
        assert!(
            payloads
                .iter()
                .all(|p| p.starts_with("lno1alice") || p == "lno1queued" || p == "lno1newest"),
            "{to_alice:?}"
        );
    }
    for (_, payloads) in &to_carol {
        assert_eq!(payloads, &["lno1carol"], "{to_carol:?}");
    }
    let accepted: Vec<_> = to_alice
        .iter()
        .map(|(_, payloads)| payloads.clone())
        .collect();
    assert_eq!(
        accepted,
        [vec!["lno1alice".to_owned()], vec!["lno1newest".to_owned()]],
        "{to_alice:?}"
    );
    alice_wallet.receive(None).await.unwrap();
    assert!(pays(&w, &mut alice_wallet).await);
}

#[tokio::test]
async fn test_publication_keeps_each_recipients_endpoints_after_reload() {
    use paykit_sdk::PaykitConfig;
    let w = World::new();
    let storage = crate::common::store();
    let (shop, _, _) = two_recipients(&w, storage.clone()).await;
    let (alice, carol) = (w.alice_id(), w.carol_id());
    let publisher = shop.app_id();
    drop(shop);
    let mut shop = Paykit::load(
        w.env(&w.bob, storage),
        PaykitConfig::default(),
        publisher,
        w.rail.clone(),
        w.timer(),
    )
    .await
    .unwrap();
    // Each stored record kept its own set across the restart (Paykit spec 8.4).
    for (to, own, other) in [
        (alice, "lno1alice", "lno1carol"),
        (carol, "lno1carol", "lno1alice"),
    ] {
        let at = format!("lrec/{}", pubky_dispatch_core::enc::b64(&to));
        let stored = shop
            .app()
            .protocol_get("paykit", at.as_bytes())
            .await
            .unwrap()
            .unwrap();
        let stored = String::from_utf8(stored).unwrap();
        assert!(stored.contains(own) && !stored.contains(other));
    }
    let alice_key = shop.app().record_key(&target(&shop, &alice, 1)).unwrap();
    // The same sets after the restart send nothing; a request with none held is answered
    // from alice's own set (Paykit spec 8.4, "Answering a list request").
    for (to, offer) in [(alice, "lno1alice"), (carol, "lno1carol")] {
        shop.publish_list_to(to, offered(offer)).await.unwrap();
    }
    assert_eq!(w.record_writes(&w.bob, &alice_key), 1);
    ask_shop(&w, &shop, None);
    receive_and_send(&mut shop).await;
    assert_eq!(
        lists_signed_to(&shop, &alice).await,
        [
            (version(1), vec!["lno1alice".to_owned()]),
            (version(2), vec!["lno1alice".to_owned()]),
        ]
    );
    assert_eq!(lists_signed_to(&shop, &carol).await.len(), 1);
}

#[tokio::test]
async fn test_publication_withdrawal_erases_the_recipients_endpoints() {
    let w = World::new();
    let (mut shop, mut alice_wallet, _) = two_recipients(&w, crate::common::store()).await;
    let alice = w.alice_id();
    let choice = format!("lrec/{}", pubky_dispatch_core::enc::b64(&alice));
    let holds = |bytes: Option<Vec<u8>>| {
        String::from_utf8(bytes.unwrap())
            .unwrap()
            .contains("lno1alice")
    };
    assert!(holds(
        shop.app()
            .protocol_get("paykit", choice.as_bytes())
            .await
            .unwrap()
    ));
    shop.withdraw_list_from(alice).await.unwrap();
    // The same write that queued the empty version erased the set (Paykit spec 8.4,
    // "Withdrawing a list"): a request is answered with nothing.
    assert!(!holds(
        shop.app()
            .protocol_get("paykit", choice.as_bytes())
            .await
            .unwrap()
    ));
    ask_shop(&w, &shop, None);
    shop.receive(None).await.unwrap();
    // Choosing her again takes a fresh set, and only that one goes.
    shop.publish_list_to(alice, offered("lno1fresh"))
        .await
        .unwrap();
    let lists = lists_signed_to(&shop, &alice).await;
    assert_eq!(
        lists,
        [
            (version(1), vec!["lno1alice".to_owned()]),
            (version(2), Vec::new()),
            (version(3), vec!["lno1fresh".to_owned()]),
        ]
    );
    alice_wallet.receive(None).await.unwrap();
    assert!(pays(&w, &mut alice_wallet).await);
}

#[tokio::test]
async fn test_publication_unknown_list_holds_back_no_change_or_withdrawal() {
    for withdraw in [false, true] {
        let w = World::new();
        let mut buyer = w.wallet("wallet").await;
        let payer = buyer.identity();
        let mut shop = w.shop().await;
        shop.app_mut().invite(&payer).await.unwrap();
        let (_, key) = unknown_list(&w, &mut shop, payer, async |shop| {
            shop.publish_list_to(payer, offered("lno1first"))
                .await
                .unwrap();
        })
        .await;
        shop.receive(None).await.unwrap();
        // The same list again needs the user's confirmation; a change or a withdrawal is a
        // newer version owed for another reason, and goes without one (Paykit spec 8.4,
        // "Publishing").
        unknown_shown(
            shop.publish_list_to(payer, offered("lno1first"))
                .await
                .unwrap_err(),
        );
        if withdraw {
            shop.withdraw_list_from(payer).await.unwrap();
        } else {
            shop.publish_list_to(payer, offered("lno1second"))
                .await
                .unwrap();
        }
        assert_eq!(w.record_writes(&w.bob, &key), 2, "withdraw {withdraw}");
        let sent = if withdraw {
            Vec::new()
        } else {
            vec!["lno1second".to_owned()]
        };
        assert_eq!(
            lists_signed_to(&shop, &payer).await.last(),
            Some(&(version(2), sent)),
            "withdraw {withdraw}"
        );
        buyer.receive(None).await.unwrap();
        assert_eq!(pays(&w, &mut buyer).await, !withdraw);
    }
}

#[tokio::test]
async fn test_publication_restore_owes_each_recipient_its_withdrawal_until_its_own_list_is_set() {
    use paykit_sdk::{AppScopes, PaykitConfig};
    let w = World::new();
    let mut alice_wallet = w.wallet("wallet").await;
    let mut carol_wallet = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    carol_wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    let mut shop = w.shop().await;
    let (alice, carol) = (w.alice_id(), w.carol_id());
    for to in [alice, carol] {
        shop.app_mut().invite(&to).await.unwrap();
    }
    shop.publish_list_to(alice, offered("lno1before"))
        .await
        .unwrap();
    alice_wallet.receive(None).await.unwrap();
    let backup = shop.backup().await.unwrap();
    drop(shop);
    let mut restored = Paykit::restore(
        w.env(&w.bob, crate::common::store()),
        PaykitConfig::default(),
        &backup,
        w.rail.clone(),
        w.timer(),
    )
    .await
    .unwrap();
    receive_and_send(&mut restored).await;
    let alice_key = restored
        .app()
        .record_key(&target(&restored, &alice, 1))
        .unwrap();
    let carol_key = restored
        .app()
        .record_key(&target(&restored, &carol, 1))
        .unwrap();
    // The restore carries no set: alice is owed the fresh withdrawal, and nothing payable
    // goes until the host sets her list (Paykit spec 8.4, "Publishing").
    assert_eq!(w.record_writes(&w.bob, &alice_key), 2);
    assert_eq!(
        lists_signed_to(&restored, &alice).await.last(),
        Some(&(version(2), Vec::new()))
    );
    restored
        .publish_list_to(alice, offered("lno1after"))
        .await
        .unwrap();
    assert_eq!(
        lists_signed_to(&restored, &alice).await.last(),
        Some(&(version(3), vec!["lno1after".to_owned()]))
    );
    // Setting alice's list changes nothing for carol, whom the restored state holds
    // nothing of: her request naming a held version still causes a withdrawal (Paykit spec
    // 8.4, "Withdrawing a list").
    let body = paykit_lib::bodies::PrivatePaymentListRequest {
        held_version: Some(version(1)),
        app_id: Some(restored.app_id()),
    }
    .to_body()
    .unwrap();
    w.inject(
        &w.carol,
        "wallet",
        &w.bob,
        &[restored.app_id()],
        paykit_lib::Kind::PrivatePaymentListRequest.as_str(),
        Vec::new(),
        body,
    );
    receive_and_send(&mut restored).await;
    assert_eq!(w.record_writes(&w.bob, &carol_key), 1);
    assert_eq!(
        lists_signed_to(&restored, &carol).await,
        [(version(1), Vec::new())]
    );
    drop(carol_wallet);
    alice_wallet.receive(None).await.unwrap();
    assert!(pays(&w, &mut alice_wallet).await);
}

#[tokio::test]
async fn test_publication_restore_withdraws_every_list_that_arrived() {
    let w = World::new();
    let (mut shop, _, _) = two_recipients(&w, crate::common::store()).await;
    shop.receive(None).await.unwrap();
    let backup = shop.backup().await.unwrap();
    drop(shop);
    let mut restored = Paykit::restore(
        w.env(&w.bob, crate::common::store()),
        paykit_sdk::PaykitConfig::default(),
        &backup,
        w.rail.clone(),
        w.timer(),
    )
    .await
    .unwrap();
    receive_and_send(&mut restored).await;
    for to in [w.alice_id(), w.carol_id()] {
        assert_eq!(
            lists_signed_to(&restored, &to).await.last(),
            Some(&(version(2), Vec::new()))
        );
    }
}

/// Half of a Private Payment List's lifetime: past it, the list is renewed (Paykit wire
/// 4.13, Renewal).
pub(crate) const HALF_LIFETIME_MS: u64 = paykit_lib::bodies::PRIVATE_LIST_MAX_AGE_MS / 2;

#[tokio::test]
async fn test_publication_renews_an_unchanged_list_past_half_its_lifetime() {
    let w = World::new();
    let mut buyer = w.wallet("wallet").await;
    let payer = buyer.identity();
    let mut shop = w.shop().await;
    shop.app_mut().invite(&payer).await.unwrap();
    shop.publish_list_to(payer, offered("lno1first"))
        .await
        .unwrap();
    buyer.receive(None).await.unwrap();
    w.clock.advance_ms(HALF_LIFETIME_MS + 1);
    // The host's call leaves the renewal to a receive, which bounds how many go.
    shop.publish_list_to(payer, offered("lno1first"))
        .await
        .unwrap();
    assert_eq!(lists_signed_to(&shop, &payer).await.len(), 1);
    // Renewed once, with the same endpoints, whatever the number of receives after it.
    for _ in 0..3 {
        receive_and_send(&mut shop).await;
        assert_eq!(
            lists_signed_to(&shop, &payer).await,
            [
                (version(1), vec!["lno1first".to_owned()]),
                (version(2), vec!["lno1first".to_owned()]),
            ]
        );
    }
    // The payer holds the renewed list in place of the first, and pays from it once the
    // first has expired.
    buyer.receive(None).await.unwrap();
    w.clock.advance_ms(HALF_LIFETIME_MS + 1);
    buyer.receive(None).await.unwrap();
    assert!(pays(&w, &mut buyer).await);
}

#[tokio::test]
async fn test_publication_does_not_renew_a_list_with_half_its_lifetime_left() {
    let w = World::new();
    let buyer = w.wallet("wallet").await;
    let payer = buyer.identity();
    let mut shop = w.shop().await;
    shop.app_mut().invite(&payer).await.unwrap();
    shop.publish_list_to(payer, offered("lno1first"))
        .await
        .unwrap();
    let key = shop.app().record_key(&target(&shop, &payer, 1)).unwrap();
    // A first receive settles what the publication and the wait left.
    shop.receive(None).await.unwrap();
    let requests = w.router.log().len();
    shop.receive(None).await.unwrap();
    let idle = w.router.log().len() - requests;
    w.clock.advance_ms(HALF_LIFETIME_MS);
    shop.receive(None).await.unwrap();
    let requests = w.router.log().len();
    shop.receive(None).await.unwrap();
    assert_eq!(w.router.log().len() - requests, idle);
    assert_eq!(w.record_writes(&w.bob, &key), 1);
    // A moment later less than half is left.
    w.clock.advance_ms(1);
    shop.receive(None).await.unwrap();
    assert_eq!(w.record_writes(&w.bob, &key), 2);
}

#[tokio::test]
async fn test_publication_renewal_waits_while_the_counterparty_is_blocked() {
    let w = World::new();
    let mut buyer = w.wallet("wallet").await;
    let payer = buyer.identity();
    let mut shop = contacts_shop(&w, crate::common::store()).await;
    shop.app_mut().invite(&payer).await.unwrap();
    receive_and_send(&mut shop).await;
    shop.publish_list_to(payer, offered("lno1first"))
        .await
        .unwrap();
    let key = shop.app().record_key(&target(&shop, &payer, 1)).unwrap();
    shop.block(&payer).await.unwrap();
    // Blocked past the list's expiry: the renewal is still owed.
    for _ in 0..3 {
        w.clock.advance_ms(HALF_LIFETIME_MS + 1);
        receive_and_send(&mut shop).await;
        assert_eq!(w.record_writes(&w.bob, &key), 1);
    }
    shop.unblock(&payer).await.unwrap();
    receive_and_send(&mut shop).await;
    assert_eq!(w.record_writes(&w.bob, &key), 2);
    buyer.receive(None).await.unwrap();
    assert!(pays(&w, &mut buyer).await);
}

#[tokio::test]
async fn test_publication_renewal_replaces_a_list_still_queued() {
    let w = World::new();
    let buyer = w.wallet("wallet").await;
    let payer = buyer.identity();
    let mut shop = w.shop().await;
    shop.app_mut().invite(&payer).await.unwrap();
    shop.app_mut().hold_queued(&payer).await.unwrap();
    shop.publish_list_to(payer, offered("lno1first"))
        .await
        .unwrap();
    w.clock.advance_ms(HALF_LIFETIME_MS + 1);
    shop.receive(None).await.unwrap();
    shop.app_mut().release_queued(&payer).await.unwrap();
    shop.receive(None).await.unwrap();
    shop.flush().await.unwrap();
    // Only the renewed list reaches the counterparty.
    let accepted: Vec<_> = lists_signed_to(&shop, &payer)
        .await
        .into_iter()
        .map(|(version, _)| version)
        .collect();
    assert_eq!(accepted, [version(2)]);
}

#[tokio::test]
async fn test_publication_renews_a_list_of_unknown_delivery_only_once_it_arrived() {
    let w = World::new();
    let buyer = w.wallet("wallet").await;
    let payer = buyer.identity();
    let mut shop = w.shop().await;
    shop.app_mut().invite(&payer).await.unwrap();
    let (issue, key) = unknown_list(&w, &mut shop, payer, async |shop| {
        shop.publish_list_to(payer, offered("lno1first"))
            .await
            .unwrap();
    })
    .await;
    // Another version waits for the user's confirmation (Paykit spec 8.4, "Publishing"; 9).
    for _ in 0..2 {
        w.clock.advance_ms(HALF_LIFETIME_MS + 1);
        shop.receive(None).await.unwrap();
        assert_eq!(w.record_writes(&w.bob, &key), 1);
    }
    // A payment from it shows that it arrived, so nothing is unknown any more (Paykit spec
    // 9, "Deliveries of unknown outcome").
    let held = paykit_sdk::ListVersion::new(issue.generation, issue.counter).unwrap();
    proof_naming(&w, shop.app_id(), Some(held), "t1");
    shop.receive(None).await.unwrap();
    assert_eq!(w.record_writes(&w.bob, &key), 2);
}

#[tokio::test]
async fn test_publication_never_renews_a_withdrawn_list() {
    let w = World::new();
    let buyer = w.wallet("wallet").await;
    let payer = buyer.identity();
    let mut shop = w.shop().await;
    shop.app_mut().invite(&payer).await.unwrap();
    shop.publish_list_to(payer, offered("lno1first"))
        .await
        .unwrap();
    shop.withdraw_list_from(payer).await.unwrap();
    let key = shop.app().record_key(&target(&shop, &payer, 1)).unwrap();
    w.clock.advance_ms(HALF_LIFETIME_MS + 1);
    shop.receive(None).await.unwrap();
    assert_eq!(w.record_writes(&w.bob, &key), 2);
}

#[tokio::test]
async fn test_publication_only_the_installation_of_the_newest_list_renews_it() {
    let w = World::new();
    let (wallet, mut shop, mut second, _) = contemporaneous_publishers(&w).await;
    let payer = wallet.identity();
    let key = shop.app().record_key(&target(&shop, &payer, 1)).unwrap();
    w.clock.advance_ms(HALF_LIFETIME_MS + 1);
    // The first installation's list was replaced by the second's: renewing it would put
    // its older endpoints back.
    receive_and_send(&mut shop).await;
    assert_eq!(w.record_writes(&w.bob, &key), 2);
    receive_and_send(&mut second).await;
    assert_eq!(w.record_writes(&w.bob, &key), 3);
    assert_eq!(
        lists_signed_to(&second, &payer).await.pop().unwrap(),
        (version(3), vec!["lno1second".to_owned()])
    );
}

#[tokio::test]
async fn test_publication_renewal_is_judged_by_the_service_time_not_the_device_clock() {
    use pubky_dispatch_client::clock::Clock;
    let w = World::new();
    let buyer = w.wallet("wallet").await;
    let payer = buyer.identity();
    let storage = crate::common::store();
    let mut shop = contacts_shop(&w, storage.clone()).await;
    shop.app_mut().invite(&payer).await.unwrap();
    let app_id = shop.app_id();
    drop(shop);
    // The device clock is behind the service by more than half of a list's lifetime.
    let device = w.device_clock(w.clock.now_ms());
    w.clock
        .advance_ms(HALF_LIFETIME_MS + pubky_dispatch_core::records::DAY_MS);
    let mut shop = w
        .load_on_clock(&w.bob, storage, app_id, std::sync::Arc::clone(&device))
        .await;
    shop.receive(None).await.unwrap();
    shop.publish_list_to(payer, offered("lno1first"))
        .await
        .unwrap();
    let key = shop.app().record_key(&target(&shop, &payer, 1)).unwrap();
    for _ in 0..2 {
        shop.receive(None).await.unwrap();
        assert_eq!(w.record_writes(&w.bob, &key), 1);
    }
    // Neither the list's age on the device clock nor its expiry there makes it due.
    device.advance_ms(2 * HALF_LIFETIME_MS + pubky_dispatch_core::records::DAY_MS);
    shop.receive(None).await.unwrap();
    assert_eq!(w.record_writes(&w.bob, &key), 1);
    w.clock.advance_ms(HALF_LIFETIME_MS + 1);
    for _ in 0..2 {
        shop.receive(None).await.unwrap();
        assert_eq!(w.record_writes(&w.bob, &key), 2);
    }
}

/// The most list renewals one receive tries (`RENEWALS_PER_RECEIVE`).
pub(crate) const RENEWALS_PER_RECEIVE: usize = 20;

#[tokio::test]
async fn test_publication_spreads_many_due_renewals_over_receives() {
    let w = World::new();
    let mut shop = contacts_shop(&w, crate::common::store()).await;
    shop.receive(None).await.unwrap();
    // One blocked counterparty whose list is the oldest, a full receive's worth of others,
    // and two more.
    let mut counters = Vec::new();
    for n in 0..RENEWALS_PER_RECEIVE + 3 {
        let name = format!("contact{n}");
        let signer = w.signer(&name, &format!("https://{name}.example"));
        let to = signer.identity().public();
        let scopes = paykit_sdk::AppScopes::new().pay().build().unwrap();
        let mut contact = w.join(&signer, "wallet", scopes).await;
        contact.app_mut().invite(&w.bob_id()).await.unwrap();
        shop.app_mut().invite(&to).await.unwrap();
        w.clock.advance_ms(1);
        shop.publish_list_to(to, offered(&format!("lno1{name}")))
            .await
            .unwrap();
        counters.push(shop.app().record_key(&target(&shop, &to, 1)).unwrap());
        if n == 0 {
            shop.block(&to).await.unwrap();
        }
    }
    let renewed = || -> Vec<usize> {
        counters
            .iter()
            .enumerate()
            .filter(|(_, key)| w.record_writes(&w.bob, key) == 2)
            .map(|(n, _)| n)
            .collect()
    };
    w.clock.advance_ms(HALF_LIFETIME_MS + 1);
    // The oldest lists go first, and the blocked counterparty takes no place among them.
    shop.receive(None).await.unwrap();
    assert_eq!(renewed(), (1..=RENEWALS_PER_RECEIVE).collect::<Vec<_>>());
    // The rest go at the next receive, and none goes twice.
    for _ in 0..2 {
        shop.receive(None).await.unwrap();
        assert_eq!(renewed(), (1..RENEWALS_PER_RECEIVE + 3).collect::<Vec<_>>());
    }
}

/// Bob's shop on a store whose reads of the outbox can fail, and alice's wallet, each of
/// which admits the other.
async fn shop_on_a_failing_outbox(
    w: &World,
) -> (Paykit, Paykit, std::sync::Arc<crate::common::FailNextKeep>) {
    let store = std::sync::Arc::new(crate::common::FailNextKeep::default());
    let mut shop = w
        .join_with(
            &w.bob,
            "publisher",
            paykit_sdk::AppScopes::new().request().build().unwrap(),
            paykit_sdk::PaykitConfig::default(),
            std::sync::Arc::clone(&store) as _,
        )
        .await;
    let mut wallet = w.wallet("wallet").await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    (shop, wallet, store)
}

async fn queued(shop: &Paykit) -> usize {
    shop.app().queued_messages("paykit").await.unwrap().len()
}

#[tokio::test]
async fn test_publishing_a_queued_list_is_no_failure_when_its_delivery_fails() {
    // A list, its withdrawal, and a list sent again are recorded and queued, and the store
    // then reads nothing of the outbox: each call succeeds, and its message goes at the next
    // flush.
    let w = World::new();
    let (mut shop, _wallet, store) = shop_on_a_failing_outbox(&w).await;
    let payer = w.alice_id();
    for withdraw in [false, true] {
        store.fail_outbox_after_queue();
        if withdraw {
            shop.withdraw_list_from(payer).await.unwrap();
        } else {
            shop.publish_list_to(payer, offered("lno1queued"))
                .await
                .unwrap();
        }
        store.heal_outbox();
        assert_eq!(queued(&shop).await, 1, "withdraw {withdraw}");
        shop.flush().await.unwrap();
        assert_eq!(queued(&shop).await, 0);
    }
    let (_, key) = unknown_list(&w, &mut shop, payer, async |shop| {
        shop.publish_list_to(payer, offered("lno1again"))
            .await
            .unwrap();
    })
    .await;
    let shown = unknown_shown(
        shop.publish_list_to(payer, offered("lno1again"))
            .await
            .unwrap_err(),
    );
    let writes = w.record_writes(&w.bob, &key);
    store.fail_outbox_after_queue();
    shop.send_list_again(&shown, paykit_sdk::UserConfirmed::new())
        .await
        .unwrap();
    store.heal_outbox();
    assert_eq!(w.record_writes(&w.bob, &key), writes + 1);
    assert_eq!(queued(&shop).await, 1);
    // The same list set again, while it is still queued: a try that fails leaves it so.
    store.fail_next_outbox_read();
    shop.publish_list_to(payer, offered("lno1again"))
        .await
        .unwrap();
    assert_eq!(w.record_writes(&w.bob, &key), writes + 1);
    assert_eq!(queued(&shop).await, 1);
    shop.flush().await.unwrap();
    assert_eq!(queued(&shop).await, 0);
}

#[tokio::test]
async fn test_publishing_a_list_that_arrived_tries_only_a_repeat_still_queued() {
    let w = World::new();
    let (mut shop, mut wallet, store) = shop_on_a_failing_outbox(&w).await;
    let (payer, publisher) = (w.alice_id(), shop.app_id());
    let offer = || offered("lno1second");
    shop.publish_list_to(payer, offered("lno1first"))
        .await
        .unwrap();
    shop.publish_list_to(payer, offer()).await.unwrap();
    // Known to have arrived: the same list set again looks for no message to deliver.
    store.fail_next_outbox_read();
    shop.publish_list_to(payer, offer()).await.unwrap();
    shop.flush().await.unwrap_err();
    // The payer names the first version: the second goes again, and its first try has no
    // answer.
    w.clock.advance_ms(2 * crate::common::HOUR_MS);
    send_list_request(&mut wallet, &shop, publisher, Some(version(1))).await;
    let unanswered = pubky_dispatch_client::testing::Fault::Unanswered {
        path: "/inbox".into(),
        after: 0,
    };
    w.alice.dispatch().fail_next(unanswered);
    shop.receive(None).await.unwrap();
    assert_eq!(queued(&shop).await, 1);
    let repeats = async |shop: &Paykit| {
        let lists = published(shop, &wallet).await;
        lists.iter().map(|list| list.repeats).collect::<Vec<_>>()
    };
    assert_eq!(repeats(&shop).await, [0, 0]);
    // The host's call still sends the repeat owed.
    shop.publish_list_to(payer, offer()).await.unwrap();
    assert_eq!(queued(&shop).await, 0);
    assert_eq!(repeats(&shop).await, [0, 1]);
}

#[tokio::test]
async fn test_sending_a_list_again_fails_while_no_version_of_it_is_queued() {
    let w = World::new();
    let (mut shop, _wallet, store) = shop_on_a_failing_outbox(&w).await;
    let payer = w.alice_id();
    let (_, key) = unknown_list(&w, &mut shop, payer, async |shop| {
        shop.publish_list_to(payer, offered("lno1again"))
            .await
            .unwrap();
    })
    .await;
    let shown = unknown_shown(
        shop.publish_list_to(payer, offered("lno1again"))
            .await
            .unwrap_err(),
    );
    // The list shown was given up, and the store fails before a newer version is reserved.
    store.fail_next_outbox_read_after_confirmation();
    let sent = shop
        .send_list_again(&shown, paykit_sdk::UserConfirmed::new())
        .await;
    assert_eq!(queued(&shop).await, 0);
    assert_eq!(w.record_writes(&w.bob, &key), 1);
    assert!(store_failed(&sent), "{sent:?}");
    // The confirmation is kept, and the next receive sends the list.
    assert_eq!(shop.lists_waiting_to_send_again().await.unwrap(), [payer]);
    shop.receive(None).await.unwrap();
    assert_eq!(w.record_writes(&w.bob, &key), 2);
    assert!(shop.lists_waiting_to_send_again().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_withdrawing_a_list_fails_while_no_version_of_it_is_queued() {
    // The withdrawal was given up undelivered, which the shop has taken or not yet, and the
    // store fails as the host withdraws the list again.
    for taken in [false, true] {
        let w = World::new();
        let (mut shop, _wallet, store) = shop_on_a_failing_outbox(&w).await;
        let payer = w.alice_id();
        shop.publish_list_to(payer, offered("lno1first"))
            .await
            .unwrap();
        give_up_withdrawal(&mut shop, payer).await;
        if taken {
            shop.receive(None).await.unwrap();
        }
        w.clock.advance_ms(crate::common::HOUR_MS);
        let key = shop.app().record_key(&target(&shop, &payer, 1)).unwrap();
        store.fail_next_outbox_read();
        let withdrawn = shop.withdraw_list_from(payer).await;
        assert_eq!(queued(&shop).await, 0, "taken {taken}");
        assert_eq!(w.record_writes(&w.bob, &key), 2, "taken {taken}");
        assert!(store_failed(&withdrawn), "taken {taken}: {withdrawn:?}");
        // The next receives send the withdrawal that is due.
        for _ in 0..2 {
            shop.receive(None).await.unwrap();
        }
        assert_eq!(w.record_writes(&w.bob, &key), 3, "taken {taken}");
    }
}

/// A call that failed as the store did.
fn store_failed(result: &paykit_sdk::Result<()>) -> bool {
    matches!(
        result,
        Err(paykit_sdk::PaykitError::Client(
            pubky_dispatch_client::app::AppError::Store(_)
        ))
    )
}
