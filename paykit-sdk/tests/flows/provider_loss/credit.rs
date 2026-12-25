//! Crediting after a provider loss: the settlement buckets marked before it came to the new
//! service in a recovery upload (Paykit spec 6 and 8.1 step 4, wire 5.7). The service holds
//! such a write at the version its transition proof gives, or, for a proof of an earlier
//! generation than the one lost, at a lower bound (Dispatch wire 7.4.14).

use std::collections::BTreeMap;

use paykit_lib::bodies::ListEndpoint;
use paykit_lib::collections::Collection;
use paykit_lib::derive::{natural_key, settlement_bucket, settlement_tag};
use paykit_lib::PaymentEndpointPayload;
use paykit_sdk::rail::Behaviour;
use paykit_sdk::{
    AppScopes, Notice, NoticeKind, PayOptions, PayOutcome, Paykit, ReceiptsOf, Refusal,
    SettlementSubject, UnrequestedPayment,
};
use pubky_dispatch_client::app::{LocalWrite, QueuedMessage, RecordTarget};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::testing::Fault;
use pubky_dispatch_core::enc::{b64, unb64_array};
use pubky_dispatch_core::records::CLOCK_TOLERANCE_MS;

use super::{declare_loss, declare_second_loss, follow_loss, recover_activity_writes};
use crate::common::{asked, btc, endpoint, possibly_delivered, World};
use crate::credit_once::{all_confirmed, paid_request, payee_target, selling};
use crate::divergent::{confirm_refused, refused_records, shown_for_a_credit, shown_paused};
use crate::period_payments::{by_user, january, monthly};
use crate::periods::{payee_request_at, writes_value};

const ON: &str = "btc-lightning-bolt12";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Occurrence {
    Request,
    Unrequested,
}

/// The settlement number `n` of the fake rail and the bucket its mark goes in.
fn settlement(shop: &Paykit, n: u64) -> ([u8; 32], u16) {
    let mut settlement = [0; 32];
    settlement[24..].copy_from_slice(&n.to_be_bytes());
    let proof = serde_json::json!({ "rail": "fake", "tx": format!("{n:064x}") });
    let id = paykit_sdk::rail::fake_settlement_id(proof.as_object().unwrap()).unwrap();
    let tag = settlement_tag(shop.app().naming_key(), &id);
    (settlement, settlement_bucket(&tag))
}

/// Three settlements of one bucket, that bucket, and a settlement of another.
fn settlements(shop: &Paykit) -> ([[u8; 32]; 3], u16, [u8; 32]) {
    let (first, bucket) = settlement(shop, 1);
    let mut same = (2..).map(|n| settlement(shop, n));
    let mut next = || same.find(|(_, other)| *other == bucket).unwrap().0;
    let in_one = [first, next(), next()];
    let (other, elsewhere) = settlement(shop, 2);
    assert_ne!(elsewhere, bucket);
    (in_one, bucket, other)
}

fn bucket_target(number: u16) -> RecordTarget {
    payee_target(
        Collection::Settlements,
        &natural_key::settlement_bucket(number),
    )
}

/// Bob's wallet, which alice's `shop` sends a Private Payment List.
async fn buyer(w: &World, shop: &mut Paykit) -> Paykit {
    let pay = AppScopes::new().pay().build().unwrap();
    let mut buyer = w.join(&w.bob, "wallet", pay).await;
    buyer.app_mut().invite(&w.alice_id()).await.unwrap();
    shop.app_mut().invite(&w.bob_id()).await.unwrap();
    let offer = ListEndpoint {
        payload: PaymentEndpointPayload::new("lno1reusable").unwrap(),
        single_use: false,
    };
    shop.publish_list_to(w.bob_id(), BTreeMap::from([(endpoint(ON), offer)]))
        .await
        .unwrap();
    buyer.receive(None).await.unwrap();
    buyer
}

/// `buyer` pays alice's `shop` in `settlement`: the shop's record of the payment.
async fn pays(
    w: &World,
    shop: &mut Paykit,
    buyer: &mut Paykit,
    how: Occurrence,
    settlement: [u8; 32],
) -> [u8; 32] {
    if how == Occurrence::Request {
        return paid_request(w, shop, buyer, ON, settlement).await.1;
    }
    w.rail.next(Behaviour::InSettlement(settlement));
    let payment = UnrequestedPayment::new(w.alice_id(), btc("0.0015"))
        .with_options(PayOptions::default().with_endpoint(endpoint(ON)));
    let outcome = buyer.pay_without_request(payment).await.outcome.unwrap();
    let PayOutcome::Paid { attempt_id, .. } = outcome else {
        panic!("{outcome:?}")
    };
    for _ in 0..2 {
        shop.receive(None).await.unwrap();
    }
    let sales = shop.payee_activity().await.unwrap();
    let sale = sales.iter().find(|s| s.attempt_id == Some(attempt_id));
    sale.unwrap().record
}

/// `shop` credits `record` with nothing confirmed, and the receipt reaches `buyer` once.
async fn credits(shop: &mut Paykit, buyer: &mut Paykit, record: &[u8; 32], case: &str) -> String {
    let credit = shop.confirm_payment(record).await;
    receipted(credit, buyer, case).await
}

/// `credit` gave a receipt, and it reaches `buyer` once.
async fn receipted(
    credit: paykit_sdk::Result<Option<String>>,
    buyer: &mut Paykit,
    case: &str,
) -> String {
    let Ok(Some(receipt)) = credit else {
        panic!("{case}: {credit:?}")
    };
    buyer.receive(None).await.unwrap();
    let received = buyer.receipts(ReceiptsOf::All).await.unwrap();
    let copies = received.iter().filter(|r| r.msg_id == receipt).count();
    assert_eq!(copies, 1, "{case}");
    receipt
}

/// Whether the service holds the bucket's current write at a lower version than `app` does.
async fn held_lower(app: &mut Paykit, number: u16) -> bool {
    let target = bucket_target(number);
    let read = app.app_mut().read_record_application(&target).await;
    let read = read.unwrap().unwrap();
    assert!(read.installed_version <= read.record.version, "{read:?}");
    read.installed_version < read.record.version
}

/// The window of the last loss is over: a payment made now is dated after it.
fn past_the_window(w: &World, uncertain_until_ms: u64) {
    let after = uncertain_until_ms + CLOCK_TOLERANCE_MS + 1_000;
    w.clock.advance_ms(after.saturating_sub(w.clock.now_ms()));
}

/// The apps of alice follow `losses` provider losses, in the order given.
async fn lost(w: &World, apps: &mut [&mut Paykit], losses: usize) {
    for n in 0..losses {
        w.clock.advance_ms(60_000);
        if n == 0 {
            declare_loss(w);
        } else {
            declare_second_loss(w);
        }
        for app in apps.iter_mut() {
            let until = follow_loss(app).await;
            past_the_window(w, until);
        }
    }
}

#[tokio::test]
async fn test_provider_loss_credit_waits_for_a_divergence_ended_before_the_receive() {
    // An upload conflicts with the record of a payment, a read shows it, and a newer write
    // ends that before the next receive: the upload may hold a receipt. A credit of that
    // payment asks the user first; one of a payment without a request by the same payer waits
    // with no refusal (Paykit spec 6, "Divergent records"; 8.1 step 4).
    for how in [Occurrence::Request, Occurrence::Unrequested] {
        let w = World::new();
        let mut shop = w.join(&w.alice, "shop", selling()).await;
        let mut buyer = buyer(&w, &mut shop).await;
        w.clock.advance_ms(60_000);
        let service = declare_loss(&w);
        let until = follow_loss(&mut shop).await;
        past_the_window(&w, until);
        let ([one, other, _], ..) = settlements(&shop);
        let (request, requested) = paid_request(&w, &mut shop, &mut buyer, ON, one).await;
        let unrequested = pays(&w, &mut shop, &mut buyer, Occurrence::Unrequested, other).await;

        service
            .make_divergent([0x5a; 16], requested, [7; 32])
            .unwrap();
        let target = payee_request_at(&request);
        shop.app_mut().read_record_fresh(&target).await.unwrap();
        let held = shop.app().shared_record(&requested).await.unwrap().unwrap();
        assert!(held.divergent, "{how:?}");
        writes_value(&mut shop, &target, held.content.value().unwrap()).await;
        let held = shop.app().shared_record(&requested).await.unwrap().unwrap();
        assert!(!held.divergent, "{how:?}");

        if how == Occurrence::Unrequested {
            let credit = shop.confirm_payment(&unrequested).await;
            assert!(matches!(credit, Ok(None)), "{credit:?}");
        }
        let refused = shop.confirm_payment(&requested).await.unwrap_err();
        assert_eq!(refused_records(&refused), vec![(requested, true, false)]);
        assert!(shown_for_a_credit(&refused), "{how:?}");
        confirm_refused(&mut shop, &refused).await;
        for record in [requested, unrequested] {
            let case = format!("{how:?} first, confirmed");
            credits(&mut shop, &mut buyer, &record, &case).await;
        }
    }
}

#[tokio::test]
async fn test_provider_loss_credit_waits_for_a_divergence_it_is_the_first_to_read() {
    // An upload conflicts with the payment's record, and nothing has read it since: the upload
    // may hold a receipt, and the credit's receipt would write over it. The credit reads the
    // record first: a request's asks the user, and that of a payment without a request waits
    // (Paykit spec 6, "Divergent records"; 8.1 step 4).
    for how in [Occurrence::Request, Occurrence::Unrequested] {
        let w = World::new();
        let mut shop = w.join(&w.alice, "shop", selling()).await;
        let mut buyer = buyer(&w, &mut shop).await;
        w.clock.advance_ms(60_000);
        let service = declare_loss(&w);
        let until = follow_loss(&mut shop).await;
        past_the_window(&w, until);
        // The new service takes the buyer's messages, and the buyer learns of it.
        shop.app_mut().invite(&w.bob_id()).await.unwrap();
        let buyers = buyer.app_mut();
        buyers.identity_of(&w.alice_id(), true).await.unwrap();
        let ([one, ..], ..) = settlements(&shop);
        let record = pays(&w, &mut shop, &mut buyer, how, one).await;
        // A read that fails is the call's error, with nothing credited.
        service.fail_next(Fault::Unreachable {
            path: format!("/records/{}", pubky_dispatch_core::enc::b64(&record)),
            after: 0,
        });
        let failed = shop.confirm_payment(&record).await;
        assert!(failed.is_err(), "{how:?}: {failed:?}");

        service.make_divergent([0x5a; 16], record, [7; 32]).unwrap();
        let credit = shop.confirm_payment(&record).await;
        assert!(shown_paused(&shop, &record).await, "{how:?}");
        if how == Occurrence::Unrequested {
            assert!(matches!(credit, Ok(None)), "{credit:?}");
        } else {
            let refused = credit.unwrap_err();
            assert_eq!(refused_records(&refused), vec![(record, true, true)]);
            assert!(shown_for_a_credit(&refused));
            confirm_refused(&mut shop, &refused).await;
            credits(&mut shop, &mut buyer, &record, "confirmed").await;
        }
    }
}

async fn credited_before_and_after(how: Occurrence, losses: usize, second_app: bool) {
    let case = format!("{how:?}, {losses} losses, second app: {second_app}");
    let w = World::new();
    let mut shop = w.join(&w.alice, "shop", selling()).await;
    let mut till = w.join(&w.alice, "till", selling()).await;
    let mut buyer = buyer(&w, &mut shop).await;
    let ([before, open, after], bucket, elsewhere) = settlements(&shop);
    let first = pays(&w, &mut shop, &mut buyer, how, before).await;
    let receipt = credits(&mut shop, &mut buyer, &first, &case).await;
    let waiting = pays(&w, &mut shop, &mut buyer, how, open).await;
    if second_app {
        till.receive(None).await.unwrap();
        // The till uploads first, so the bucket at the new service is from its upload.
        lost(&w, &mut [&mut till, &mut shop], losses).await;
    } else {
        lost(&w, &mut [&mut shop], losses).await;
    }
    // A proof of the generation just lost dates an upload; one of an earlier generation
    // doesn't (Dispatch wire 7.4.14, "Generations").
    assert_eq!(held_lower(&mut shop, bucket).await, losses > 1, "{case}");

    // The payment credited before keeps its one receipt, and nothing else paid in its
    // settlement is credited, whatever the user confirms.
    let again = shop.confirm_payment_with(&first, all_confirmed()).await;
    assert_eq!(again.unwrap(), Some(receipt), "{case}");
    let same = pays(&w, &mut shop, &mut buyer, Occurrence::Request, before).await;
    let twice = shop.confirm_payment_with(&same, all_confirmed()).await;
    assert!(matches!(twice, Ok(None)), "{case}: {twice:?}");

    // The payment left uncredited before, whose own record came in the upload too, may have
    // been credited at the lost service: a request's is credited once the user confirms, one
    // without a request never by hand (Paykit spec 8.1 step 4).
    let unconfirmed = shop.confirm_payment(&waiting).await;
    let credit = shop.confirm_payment_with(&waiting, all_confirmed()).await;
    if how == Occurrence::Request {
        let refused = unconfirmed.unwrap_err();
        assert_eq!(refused.refusal(), Some(&Refusal::MaybeCredited), "{case}");
        receipted(credit, &mut buyer, &case).await;
    } else {
        assert!(matches!(unconfirmed, Ok(None)), "{case}: {unconfirmed:?}");
        assert!(matches!(credit, Ok(None)), "{case}: {credit:?}");
    }

    // Later payments are credited, in the same bucket and in a new one.
    for settlement in [after, elsewhere] {
        let record = pays(&w, &mut shop, &mut buyer, how, settlement).await;
        credits(&mut shop, &mut buyer, &record, &case).await;
        let same = pays(&w, &mut shop, &mut buyer, Occurrence::Request, settlement).await;
        let twice = shop.confirm_payment_with(&same, all_confirmed()).await;
        assert!(matches!(twice, Ok(None)), "{case}: {twice:?}");
        if second_app {
            till.receive(None).await.unwrap();
            let twice = till.confirm_payment_with(&same, all_confirmed()).await;
            assert!(matches!(twice, Ok(None)), "{case}, by the till: {twice:?}");
        }
    }
    // The first bucket is a write at the new service now, with the marks from before.
    assert!(!held_lower(&mut shop, bucket).await, "{case}");
    let same = pays(&w, &mut shop, &mut buyer, Occurrence::Request, before).await;
    let twice = shop.confirm_payment_with(&same, all_confirmed()).await;
    assert!(matches!(twice, Ok(None)), "{case}: {twice:?}");
}

#[tokio::test]
async fn test_provider_loss_credit_after_one_loss() {
    for how in [Occurrence::Request, Occurrence::Unrequested] {
        for second_app in [false, true] {
            credited_before_and_after(how, 1, second_app).await;
        }
    }
}

#[tokio::test]
async fn test_provider_loss_request_credited_after_two_losses() {
    for second_app in [false, true] {
        credited_before_and_after(Occurrence::Request, 2, second_app).await;
    }
}

#[tokio::test]
async fn test_provider_loss_payment_without_a_request_credited_after_two_losses() {
    for second_app in [false, true] {
        credited_before_and_after(Occurrence::Unrequested, 2, second_app).await;
    }
}

#[tokio::test]
async fn test_provider_loss_divergent_bucket_replaced_by_a_credit_by_hand() {
    // Two uploads of one bucket conflict: which other marks the lost service held can't be
    // told, so a payment of the bucket isn't credited by itself. The user, shown that, credits
    // it by hand. The credit writes its mark beside the bucket's own, which ends the
    // divergence, and the next payment of the bucket is credited by itself (Paykit spec 8.1
    // step 4, wire 5.7, "Repairing").
    let w = World::new();
    let mut shop = w.join(&w.alice, "shop", selling()).await;
    let mut phone = w.join(&w.alice, "phone", selling()).await;
    let mut buyer = buyer(&w, &mut shop).await;
    let ([before, by_hand, alone], bucket, _) = settlements(&shop);
    let how = Occurrence::Request;
    let first = pays(&w, &mut shop, &mut buyer, how, before).await;
    credits(&mut shop, &mut buyer, &first, "before").await;
    phone.receive(None).await.unwrap();
    let target = bucket_target(bucket);
    recover_activity_writes(&w, &mut shop, &mut phone, &[(&target, false)]).await;
    let until = follow_loss(&mut shop).await;
    past_the_window(&w, until);
    let key = shop.app().record_key(&target).unwrap();
    assert!(is_divergent(&shop, &key).await);

    let record = pays(&w, &mut shop, &mut buyer, how, by_hand).await;
    for _ in 0..2 {
        let refused = shop.confirm_payment(&record).await.unwrap_err();
        assert_eq!(refused.refusal(), Some(&Refusal::MaybeCredited));
        shop.receive(None).await.unwrap();
        shop.reconcile().await.unwrap();
    }
    let credit = shop.confirm_payment_with(&record, all_confirmed()).await;
    receipted(credit, &mut buyer, "by hand").await;
    assert!(!is_divergent(&shop, &key).await);
    let next = pays(&w, &mut shop, &mut buyer, how, alone).await;
    credits(&mut shop, &mut buyer, &next, "after").await;
    for settlement in [before, by_hand, alone] {
        let same = pays(&w, &mut shop, &mut buyer, how, settlement).await;
        let twice = shop.confirm_payment_with(&same, all_confirmed()).await;
        assert!(matches!(twice, Ok(None)), "{twice:?}");
    }
}

#[tokio::test]
async fn test_provider_loss_credit_by_hand_tells_of_a_settlement_a_divergent_bucket_credits_twice()
{
    // The till's upload marks a settlement as credited, and the shop once saw it credited to
    // another occurrence. Nothing vouches for the upload's version, and it is divergent, so
    // its marks aren't kept when it is read. The shop's credit by hand of another payment
    // replaces the upload and leaves the lower of the two marks: it keeps both and tells the
    // user first (Paykit wire 5.7, "Seen marks"). With no such mark it tells nothing.
    for twice in [true, false] {
        let w = World::new();
        let mut shop = w.join(&w.alice, "shop", selling()).await;
        let mut till = w.join(&w.alice, "till", selling()).await;
        let mut buyer = buyer(&w, &mut shop).await;
        let ([before, by_hand, _], bucket, _) = settlements(&shop);
        let how = Occurrence::Request;
        let first = pays(&w, &mut till, &mut buyer, how, before).await;
        credits(&mut till, &mut buyer, &first, "before").await;
        let key = till.app().record_key(&bucket_target(bucket)).unwrap();
        let (at, value) = kept_marks(&till).await.pop().unwrap();
        let mut value: serde_json::Value = serde_json::from_slice(&value).unwrap();
        let mut mark = unb64_array::<23>(value["d"]["mark"].as_str().unwrap()).unwrap();
        assert!(at.ends_with(b64(&mark).as_bytes()));
        if twice {
            // The same settlement and kind, of an occurrence whose tag is lower.
            mark[13..21].fill(0);
            value["d"]["mark"] = b64(&mark).into();
            let row = LocalWrite::Put {
                key: format!("sm/{}/{}", b64(&key), b64(&mark)).into_bytes(),
                value: serde_json::to_vec(&value).unwrap(),
            };
            let kept = shop.app_mut().protocol_commit("paykit", &[row]).await;
            kept.unwrap();
        }
        w.clock.advance_ms(60_000);
        declare_loss(&w);
        past_the_window(&w, follow_loss(&mut till).await);
        w.clock.advance_ms(60_000);
        let service = declare_second_loss(&w);
        past_the_window(&w, follow_loss(&mut till).await);
        service.make_divergent([0x5a; 16], key, [7; 32]).unwrap();
        past_the_window(&w, follow_loss(&mut shop).await);

        let record = pays(&w, &mut shop, &mut buyer, how, by_hand).await;
        let refused = shop.confirm_payment(&record).await.unwrap_err();
        assert_eq!(refused.refusal(), Some(&Refusal::MaybeCredited));
        let held = shop.app().shared_record(&key).await.unwrap().unwrap();
        assert!(held.divergent && !held.authenticated);
        assert_eq!(kept_marks(&shop).await.len(), usize::from(twice));
        let credit = shop.confirm_payment_with(&record, all_confirmed()).await;
        receipted(credit, &mut buyer, "by hand").await;
        assert!(!is_divergent(&shop, &key).await);
        let notices = shop.notices().await.unwrap();
        let told = |n: &&Notice| n.kind == NoticeKind::SettlementCreditedTwice;
        let told: Vec<_> = notices.iter().filter(told).collect();
        assert_eq!(told.len(), usize::from(twice), "{notices:?}");
        if let [notice] = told[..] {
            let settlement = mark[..12].try_into().unwrap();
            let subject = SettlementSubject::Conflicting { bucket, settlement };
            assert_eq!(notice.settlement, Some(subject));
            assert_eq!(notice.settlement_marks.len(), 2);
        }
    }
}

/// The settlement marks `app` keeps as seen.
async fn kept_marks(app: &Paykit) -> Vec<(Vec<u8>, Vec<u8>)> {
    app.app().protocol_scan("paykit", b"sm/").await.unwrap()
}

/// Whether the latest view `app` read of the record at `key` shows it divergent.
async fn is_divergent(app: &Paykit, key: &[u8; 32]) -> bool {
    let held = app.app().shared_record(key).await.unwrap();
    held.unwrap().divergent
}

/// Alice's `shop` credits the payment of `record`, and the answer to its batch is lost.
/// Returns the receipt kept with the batch.
async fn credit_unanswered(w: &World, shop: &mut Paykit, record: &[u8; 32]) -> QueuedMessage {
    let path = "/ops".into();
    w.alice.dispatch().fail_next(Fault::LoseAnswer { path });
    let unanswered = shop.confirm_payment(record).await.unwrap_err();
    let kept = unanswered.kept_batch();
    assert!(kept.is_some(), "{unanswered:?}");
    let queued = shop.app().queued_messages("paykit").await.unwrap();
    queued.into_iter().find(|m| m.kept_batch == kept).unwrap()
}

/// The receipts `shop` was restored with whose delivery it hasn't told its host of yet.
async fn receipts_waiting(shop: &Paykit) -> Vec<String> {
    let markers = shop.app().protocol_scan("paykit", b"ir/").await.unwrap();
    let id = |key: Vec<u8>| {
        let key = String::from_utf8(key).unwrap();
        key.rsplit('/').next().unwrap().to_owned()
    };
    markers.into_iter().map(|(key, _)| id(key)).collect()
}

#[tokio::test]
async fn test_provider_loss_restored_receipt_of_an_unanswered_credit_is_told_possibly_delivered() {
    for losses in [1, 2] {
        let w = World::new();
        let mut shop = w.join(&w.alice, "shop", selling()).await;
        let mut till = w.join(&w.alice, "till", selling()).await;
        let mut buyer = buyer(&w, &mut shop).await;
        let (settlement, _) = settlement(&shop, 1);
        let record = pays(&w, &mut shop, &mut buyer, Occurrence::Request, settlement).await;
        let receipt = credit_unanswered(&w, &mut shop, &record).await;
        // The till reads the receipt the shop wrote.
        till.receive(None).await.unwrap();
        let backup = shop.backup().await.unwrap();
        drop(shop);
        lost(&w, &mut [&mut till], losses).await;
        let mut shop = super::restored(&w, &backup).await;
        follow_loss(&mut shop).await;
        shop.receive(None).await.unwrap();
        // Nothing shows whether another copy finished the delivery: the receipt doesn't go
        // by itself, and the host is told (Paykit spec 7.2, "What a restore loses").
        buyer.receive(None).await.unwrap();
        assert!(buyer.receipts(ReceiptsOf::All).await.unwrap().is_empty());
        assert_eq!(
            shop.confirm_payment(&record).await.unwrap(),
            Some(receipt.msg_id.clone())
        );
        assert!(
            possibly_delivered(&shop, &receipt.msg_id).await,
            "{losses} losses"
        );
    }
}

#[tokio::test]
async fn test_provider_loss_restored_receipt_of_a_period_waits_while_its_request_doesnt_read() {
    // A Billing Period's receipt is checked against its request, in a record of its own. While
    // that one was refused, the receipt says nothing yet, and the receive goes on to its later
    // steps (Paykit spec 6, "Verified receipts", and 7.2, "What a restore loses").
    let w = World::new();
    let mut shop = w.join(&w.alice, "shop", selling()).await;
    let mut till = w.join(&w.alice, "till", selling()).await;
    let mut buyer = buyer(&w, &mut shop).await;
    let sent = shop.send_request(w.bob_id(), monthly()).await.unwrap();
    let subscription = sent.request.unwrap();
    buyer.receive(None).await.unwrap();
    buyer.accept_subscription(&subscription).await.unwrap();
    let paid = by_user(&mut buyer, &subscription, january(), PayOptions::default()).await;
    assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
    shop.receive(None).await.unwrap();
    let period = shop.payee_activity().await.unwrap()[0].periods[0].record;
    let receipt = credit_unanswered(&w, &mut shop, &period).await.msg_id;
    till.receive(None).await.unwrap();
    let backup = shop.backup().await.unwrap();
    drop(shop);
    lost(&w, &mut [&mut till], 1).await;

    // The till writes the subscription's request as a value no reader takes.
    let target = payee_request_at(&subscription);
    let held = till.app_mut().read_record(&target).await.unwrap().unwrap();
    let readable = held.content.value().unwrap().to_vec();
    let mut value: serde_json::Value = serde_json::from_slice(&readable).unwrap();
    value["v"] = serde_json::json!(99);
    writes_value(&mut till, &target, &serde_json::to_vec(&value).unwrap()).await;
    let mut shop = super::restored(&w, &backup).await;
    assert!(asked(&shop, &w.bob_id()).await.is_empty());
    follow_loss(&mut shop).await;
    shop.receive(None).await.unwrap();
    let request = shop.app().record_key(&target).unwrap();
    let request = shop.app().shared_record(&request).await.unwrap().unwrap();
    assert!(request.flagged || request.not_taken, "{request:?}");
    assert_eq!(receipts_waiting(&shop).await, [receipt.as_str()]);
    assert!(!possibly_delivered(&shop, &receipt).await);
    // The re-sends a loss asks for go out after the restored receipts are noted.
    assert!(!asked(&shop, &w.bob_id()).await.is_empty());

    // Once the request reads again, the next receive tells the host of the receipt.
    writes_value(&mut till, &target, &readable).await;
    shop.receive(None).await.unwrap();
    assert!(receipts_waiting(&shop).await.is_empty());
    assert!(possibly_delivered(&shop, &receipt).await);
    buyer.receive(None).await.unwrap();
    assert!(buyer.receipts(ReceiptsOf::All).await.unwrap().is_empty());
}
