//! What a payment checks of the journal (Paykit spec 7.2): the entries of its own obligation
//! in full, their messages' signatures included, and of every other one that it reads and
//! pays the claim it names. So a payment never verifies the earlier payments again, and no
//! entry that could be of its obligation is passed over.

use paykit_lib::AttemptId;
use paykit_sdk::rail::Behaviour;
use paykit_sdk::{PayOptions, PayOutcome, Paykit, RequestRef};
use pubky_dispatch_client::app::LocalWrite;
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_core::enc::{b64, unb64};
use serde_json::Value;

use crate::common::{draft, request_from, World};
use crate::local_state::{corrupt, held, held_json, journal, put};

/// The signatures an entry of a request paid keeps: those of the certificates of its request
/// and of its destination's carrier.
const SIGNATURES: [&str; 2] = ["/d/request/cert/sig", "/d/carrier/cert/sig"];

/// `count` requests of bob's, received by alice's wallet.
async fn requests(
    w: &World,
    wallet: &mut Paykit,
    shop: &mut Paykit,
    count: usize,
) -> Vec<RequestRef> {
    let mut requests = Vec::new();
    for _ in 0..count {
        requests.push(request_from(shop, w.alice_id(), draft("1", w.clock.now_ms())).await);
    }
    wallet.receive(None).await.unwrap();
    requests
}

/// Pay `request`, the payment method refusing it: its entry is finished, and the request can
/// be paid again.
async fn refused(w: &World, wallet: &mut Paykit, request: &RequestRef) -> AttemptId {
    w.rail.next(Behaviour::Refuse);
    let failed = pay(wallet, request).await.unwrap();
    assert!(matches!(failed, PayOutcome::Failed { .. }), "{failed:?}");
    failed.attempt_id()
}

async fn pay(wallet: &mut Paykit, request: &RequestRef) -> paykit_sdk::Result<PayOutcome> {
    wallet
        .pay_request(request, PayOptions::default())
        .await
        .outcome
}

/// Pay `request` over a journal that stops it: refused as a corrupt store, with nothing
/// handed to the payment method.
async fn assert_stopped(w: &World, wallet: &mut Paykit, request: &RequestRef, why: &str) {
    let before = w.rail.all_pay_calls();
    let error = pay(wallet, request).await.unwrap_err();
    assert!(corrupt(&error), "{why}: {error:?}");
    assert_eq!(w.rail.all_pay_calls(), before, "{why}");
}

/// `entry` with the signature at `at` changed in one byte, everything else as it was.
fn forged(entry: &Value, at: &str) -> Value {
    let mut entry = entry.clone();
    let sig = entry.pointer_mut(at).unwrap();
    let mut bytes = unb64(sig.as_str().unwrap()).unwrap();
    bytes[0] ^= 1;
    *sig = Value::String(b64(&bytes));
    entry
}

/// The journal's first and last entry, in the order a scan reads them.
fn ends(attempts: &[AttemptId]) -> [AttemptId; 2] {
    let mut sorted = attempts.to_vec();
    sorted.sort_by_key(journal);
    [sorted[0], sorted[sorted.len() - 1]]
}

#[tokio::test]
async fn test_journal_checks_bad_signature_of_the_obligation_stops_its_payment() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = requests(&w, &mut wallet, &mut shop, 1).await[0];
    let earlier = refused(&w, &mut wallet, &request).await;
    let entry = held_json(&wallet, &journal(&earlier)).await;
    for at in SIGNATURES {
        put(&mut wallet, &journal(&earlier), &forged(&entry, at)).await;
        assert_stopped(&w, &mut wallet, &request, at).await;
    }
    put(&mut wallet, &journal(&earlier), &entry).await;
    let paid = pay(&mut wallet, &request).await.unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
}

#[tokio::test]
async fn test_journal_checks_bad_signature_of_another_request_stops_only_its_own_payment() {
    for at in SIGNATURES {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let [other, request] = requests(&w, &mut wallet, &mut shop, 2).await[..] else {
            panic!("two requests");
        };
        let damaged = refused(&w, &mut wallet, &other).await;
        let entry = held_json(&wallet, &journal(&damaged)).await;
        put(&mut wallet, &journal(&damaged), &forged(&entry, at)).await;
        let paid = pay(&mut wallet, &request).await.unwrap();
        assert!(matches!(paid, PayOutcome::Paid { .. }), "{at}: {paid:?}");
        assert_stopped(&w, &mut wallet, &other, at).await;
    }
}

#[tokio::test]
async fn test_journal_checks_wrong_claim_in_any_entry_stops_a_payment() {
    // An entry that names a claim it doesn't pay could be of the obligation being paid.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let requests = requests(&w, &mut wallet, &mut shop, 4).await;
    let mut earlier = Vec::new();
    for request in &requests[1..] {
        earlier.push(refused(&w, &mut wallet, request).await);
    }
    for (at, other) in std::iter::zip(ends(&earlier), ends(&earlier).into_iter().rev()) {
        let entry = held_json(&wallet, &journal(&at)).await;
        let other = held_json(&wallet, &journal(&other)).await;
        let mut wrong = entry.clone();
        wrong["d"]["obligation"] = other["d"]["obligation"].clone();
        assert_ne!(wrong, entry);
        // Whole entries of another attempt under this one's key are refused the same way.
        for damaged in [wrong, other] {
            put(&mut wallet, &journal(&at), &damaged).await;
            assert_stopped(&w, &mut wallet, &requests[0], "another claim").await;
        }
        put(&mut wallet, &journal(&at), &entry).await;
    }
    let paid = pay(&mut wallet, &requests[0]).await.unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
}

#[tokio::test]
async fn test_journal_checks_unreadable_entry_anywhere_stops_a_payment() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let requests = requests(&w, &mut wallet, &mut shop, 4).await;
    let mut earlier = Vec::new();
    for request in &requests[1..] {
        earlier.push(refused(&w, &mut wallet, request).await);
    }
    for at in ends(&earlier) {
        let key = journal(&at);
        let entry = held(&wallet, &key).await.unwrap();
        for damaged in [entry[..entry.len() - 1].to_vec(), Vec::new()] {
            put_bytes(&mut wallet, &key, damaged).await;
            assert_stopped(&w, &mut wallet, &requests[0], "unreadable").await;
        }
        put_bytes(&mut wallet, &key, entry).await;
    }
    let paid = pay(&mut wallet, &requests[0]).await.unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
}

/// Put `value` at `key` of Paykit's state, as it is.
async fn put_bytes(app: &mut Paykit, key: &str, value: Vec<u8>) {
    app.app_mut()
        .protocol_commit(
            "paykit",
            &[LocalWrite::Put {
                key: key.as_bytes().to_vec(),
                value,
            }],
        )
        .await
        .unwrap();
}
