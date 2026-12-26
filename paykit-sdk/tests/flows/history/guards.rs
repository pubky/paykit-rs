//! What still keeps a payment back where a record couldn't take what a history file holds, and
//! what must not be kept back or written back (Paykit spec 6.1, "Not here" and "Joining").

use paykit_sdk::{HistoryWork, PayOptions, Paykit, Refusal, RequestRef};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::testing::Fault;
use pubky_dispatch_core::records::DAY_MS;

use super::format::Side;
use super::mover::{json, Mover, MOVES_AFTER_MS};
use super::payee::credits;
use super::payer::renew_shop;
use super::periods::{moves, proof_of, record};
use super::{by_hand, day_0, idle, payments, read, works, Folder, NoFolder, Sent, MONTH_MS};
use crate::common::World;
use crate::credit_once::selling;
use crate::over_a_delete::keys_from;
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
    sent.stop(&w, &mut wallet, by_payee).await;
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

/// A request was paid and moved, and comes again. The wallet has read the proof in the file, and
/// can't write it into the record before it has the key of a new data epoch. That stops nothing
/// else it does while idle, and the record takes the proof once the key comes.
#[tokio::test]
async fn test_history_unwritten_proof_stops_no_idle_work() {
    let (w, _shop, mut wallet) = day_0().await;
    let sent = Sent::new(&w, "paid", None);
    sent.comes_to(&w, &mut wallet).await;
    by_hand(&w, &mut wallet, &sent.request).await.unwrap();
    let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
    w.clock.advance_ms(MONTH_MS);
    let moved = sent.payer_record(&mover);
    mover.run(&[moved]);
    let mut later = w.wallet("later").await;
    sent.comes_to(&w, &mut later).await;
    looks_up_without_writing(&w, &mut later, &sent.request).await;
    let epoch = later.app().data_epoch() + 1;
    w.alice.next_doc(|body| body.data_epoch = epoch).unwrap();
    later.app_mut().refresh_identity().await.unwrap();
    works(&*w.homeserver, &mut later, HistoryWork::idle()).await;
    assert!(!mover.has_proof(&moved.0));
    keys_from(&w.alice, &later, epoch);
    idle(&w, &mut later).await;
    let held = later.app().shared_record(&moved.0).await.unwrap();
    let held = json(held.unwrap().content.value().unwrap());
    assert!(!held["proof"].is_null());
}

/// February was paid and moved, so the shop's side has a history. January never had a record, and
/// that of its request doesn't note it: the shop sends its details, and none for February. So it
/// is where an app of a later version moved February without a note, and where the Homeserver was
/// set back to before the move.
#[tokio::test]
async fn test_history_period_without_a_note_takes_details() {
    for (noted, set_back) in [(true, false), (true, true), (false, false), (false, true)] {
        let (w, mut shop, mut wallet) = day_0().await;
        let (request, sale) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
        let mover = Mover::join(&w, &w.bob, "mover", Side::Payee(None), &shop);
        let paid = record(&mover, &request, february());
        let proof = proof_of(&w, &mut shop, &request, &sale, february()).await;
        w.deliver(&w.alice, "wallet", &w.bob, &[shop.app_id()], &proof);
        read(&mut shop).await;
        credits(&mut shop, &paid.0).await;
        w.clock.set_ms(february().ends_at + MOVES_AFTER_MS);
        match noted {
            true => moves(&mover, &request, february()),
            false => mover.run(&[paid]),
        }
        if set_back {
            mover.set_back(None);
        }
        renew_shop(&w);
        let mut till = w.join(&w.bob, "till", selling()).await;
        // Both read the index before they are asked to send anything.
        for app in [&mut shop, &mut till] {
            read(app).await;
            idle(&w, app).await;
        }
        let until = w.clock.now_ms() + DAY_MS;
        for app in [&mut shop, &mut till] {
            let again = details(february(), "lnbc2invoice", until);
            let again = app.send_period_details(&sale, again).await;
            assert!(again.is_err(), "{noted} {set_back}: {again:?}");
        }
        let first = details(january(), "lnbc3invoice", until);
        let first = till.send_period_details(&sale, first).await;
        assert!(first.is_ok(), "{noted} {set_back}: {first:?}");
    }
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
