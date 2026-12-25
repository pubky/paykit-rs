//! What still keeps a payment back where a record couldn't take what a history file holds, and
//! what must not be kept back or written back (Paykit spec 6.1, "Not here" and "Joining").

use paykit_lib::derive::natural_key;
use paykit_sdk::{HistoryWork, PayOptions, Paykit, Refusal, RequestRef};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::testing::Fault;
use pubky_dispatch_core::records::DAY_MS;

use super::format::Side;
use super::mover::{json, Mover, MOVES_AFTER_MS};
use super::payee::credits;
use super::payer::renew_shop;
use super::periods::{proof_of, record};
use super::{by_hand, day_0, idle, payments, read, works, Folder, NoFolder, Sent, MONTH_MS};
use crate::common::World;
use crate::credit_once::selling;
use crate::period_payments::{details, february, january, monthly, subscribed_to};

/// `wallet` reads the files before its user acts on `request`, and the Dispatch is away when it
/// writes what its record lacks of them.
async fn looks_up_without_writing(w: &World, wallet: &mut Paykit, request: &RequestRef) {
    let own = NoFolder::of(w);
    own.says(Folder::There);
    let mut work = HistoryWork::before(*request, None);
    let failed = loop {
        match wallet.next_history_step(&mut work).await {
            Ok(Some(step)) => {
                let asked = own.files_asked(&Side::Payer);
                let answer = step.run(&*own).await;
                if own.files_asked(&Side::Payer) > asked {
                    w.alice.dispatch().fail_next(Fault::Unreachable {
                        path: "/ops".into(),
                        after: 0,
                    });
                }
                wallet.finish_history_step(&mut work, answer).await.unwrap();
            }
            end => break end.is_err(),
        }
    };
    assert!(failed, "the write went through");
}

/// A request was cancelled, or rejected, and moved. It comes again, and the Dispatch is away when
/// the wallet writes the stop from the file into the record. The stop refuses the payment all the
/// same, and the record takes it later.
async fn unwritten_stop_refuses_the_payment(by_payee: bool, stop: &str, refusal: Refusal) {
    let (w, _shop, mut wallet) = day_0().await;
    let sent = Sent::new(&w, "stopped", None);
    sent.comes_to(&w, &mut wallet).await;
    if by_payee {
        w.inject(
            &w.bob,
            "shop",
            &w.alice,
            &[wallet.app_id()],
            "paykit.payment_request_cancellation",
            vec![sent.request.request_hash],
            serde_json::Map::new(),
        );
        read(&mut wallet).await;
    } else {
        wallet.reject_request(&sent.request, None).await.unwrap();
    }
    let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
    w.clock.advance_ms(MONTH_MS);
    let moved = sent.payer_record(&mover);
    mover.run(&[moved]);
    let mut later = w.wallet("later").await;
    sent.comes_to(&w, &mut later).await;
    looks_up_without_writing(&w, &mut later, &sent.request).await;
    let held = || json(&mover.value(&moved.0).unwrap());
    assert!(held()[stop].is_null(), "{stop}");

    let options = PayOptions::default();
    let paid = later.pay_request(&sent.request, options).await.outcome;
    let refused = paid.unwrap_err().refusal().cloned();
    assert_eq!(refused, Some(refusal));
    idle(&w, &mut later).await;
    assert!(!held()[stop].is_null(), "{stop}");
    assert_eq!(payments(&w), 0);
}

#[tokio::test]
async fn test_history_unwritten_cancellation_refuses_the_payment() {
    unwritten_stop_refuses_the_payment(true, "cancellation", Refusal::Cancelled).await;
}

#[tokio::test]
async fn test_history_unwritten_rejection_refuses_the_payment() {
    unwritten_stop_refuses_the_payment(false, "response", Refusal::Rejected).await;
}

/// Alice cancelled a subscription, and its record moved. The request comes again, and the Dispatch
/// is away when the wallet writes the cancellation from the file into the record. It can't be
/// accepted all the same.
#[tokio::test]
async fn test_history_unwritten_cancellation_refuses_the_acceptance() {
    let (w, mut shop, mut wallet) = day_0().await;
    let mut plan = monthly();
    plan.proposal_expires_at_ms = None;
    let (request, _) = subscribed_to(&w, &mut shop, &mut wallet, plan).await;
    wallet.cancel_request(&request, None).await.unwrap();
    let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
    let natural = natural_key::request_record(&request.payee, &request.request_hash);
    let key = mover.key(&natural);
    let held = mover.value(&key).unwrap();
    let held = paykit_lib::records::ActivityRecord::read(
        &held,
        &w.alice_id(),
        paykit_lib::records::ActivitySide::Payer,
    );
    let asked = held.unwrap().request.unwrap().plaintext().clone();
    w.clock.advance_ms(MONTH_MS);
    mover.run(&[(key, 0)]);
    let mut later = w.wallet("later").await;
    w.deliver(&w.bob, "shop", &w.alice, &[later.app_id()], &asked);
    read(&mut later).await;
    looks_up_without_writing(&w, &mut later, &request).await;
    assert!(json(&mover.value(&key).unwrap())["cancellation"].is_null());

    let accepted = later.accept_subscription(&request).await;
    let refused = accepted.unwrap_err().refusal().cloned();
    assert_eq!(refused, Some(Refusal::Cancelled));
}

/// February was paid and moved, so the shop's side has a history. No file lists January, which
/// never had a record: the shop sends its details, and none for February.
#[tokio::test]
async fn test_history_unlisted_period_takes_details() {
    let (w, mut shop, mut wallet) = day_0().await;
    let (request, sale) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
    let mover = Mover::join(&w, &w.bob, "mover", Side::Payee(None), &shop);
    let paid = record(&mover, &request, february());
    let proof = proof_of(&w, &mut shop, &request, &sale, february()).await;
    w.deliver(&w.alice, "wallet", &w.bob, &[shop.app_id()], &proof);
    read(&mut shop).await;
    credits(&mut shop, &paid.0).await;
    w.clock.set_ms(february().ends_at + MOVES_AFTER_MS);
    mover.run(&[paid]);
    renew_shop(&w);
    let mut till = w.join(&w.bob, "till", selling()).await;
    // It reads the index before it is asked to send anything.
    idle(&w, &mut till).await;
    let until = w.clock.now_ms() + DAY_MS;

    let again = details(february(), "lnbc2invoice", until);
    let again = till.send_period_details(&sale, again).await;
    assert!(again.is_err(), "{again:?}");
    let first = details(january(), "lnbc3invoice", until);
    let first = till.send_period_details(&sale, first).await;
    assert!(first.is_ok(), "{first:?}");
}

/// The tablet didn't get a cancellation that moved with its record, and keeps its copy over the
/// delete. What the files hold refuses the payment, and nothing is written back.
#[tokio::test]
async fn test_history_copy_over_a_delete_takes_nothing_from_a_file() {
    let (w, _shop, mut wallet) = day_0().await;
    let mut tablet = w.wallet("tablet").await;
    let sent = Sent::new(&w, "stopped", None);
    sent.comes_to(&w, &mut wallet).await;
    read(&mut tablet).await;
    w.inject(
        &w.bob,
        "shop",
        &w.alice,
        &[wallet.app_id()],
        "paykit.payment_request_cancellation",
        vec![sent.request.request_hash],
        serde_json::Map::new(),
    );
    read(&mut wallet).await;
    let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
    w.clock.advance_ms(MONTH_MS);
    let moved = sent.payer_record(&mover);
    mover.run(&[moved]);
    read(&mut tablet).await;

    let work = HistoryWork::before(sent.request, None);
    works(&*w.homeserver, &mut tablet, work).await;
    assert!(!mover.holds(&moved.0));
    let refused = by_hand(&w, &mut tablet, &sent.request).await;
    assert_eq!(refused, Err(Refusal::Cancelled));
    assert_eq!(payments(&w), 0);
}
