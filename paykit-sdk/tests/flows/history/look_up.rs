//! What an app reads at the Homeserver before its user acts, and what it does with a file (Paykit
//! spec 6.1, "Not here", "Joining" and "Automatic payments").

use std::sync::Arc;

use paykit_lib::derive::natural_key;
use paykit_lib::records::{ActivityRecord, ActivitySide};
use paykit_sdk::{HistoryWork, PayOptions, PayOutcome, Paykit, Refusal, RequestRef};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_core::message::MessagePlaintext;
use pubky_dispatch_core::records::DAY_MS;

use super::format::Side;
use super::mover::{json, Mover, MOVES_AFTER_MS};
use super::periods::{by_user, confirmed_by_january};
use super::{
    by_hand, day_0, doubt, idle, payments, pays_by_itself, read, wallet_at, works, Folder,
    NoFolder, Sent, MONTH_MS,
};
use crate::common::{FinishRestore, World};
use crate::period_payments::{by_policy, february, january, monthly, subscribed_to};
use crate::provider_loss::{declare_loss, follow_loss};

/// The payer's record of `sent` as the Dispatch holds it, changed by `change`.
fn changed(w: &World, mover: &Mover, sent: &Sent, change: impl FnOnce(&mut ActivityRecord)) {
    let held = mover.value(&sent.payer_record(mover).0).unwrap();
    let mut record = ActivityRecord::read(&held, &w.alice_id(), ActivitySide::Payer).unwrap();
    change(&mut record);
    let target = Side::Payer.record(&sent.natural_key());
    mover.overwrite(&target, &record.to_json().unwrap());
}

/// A file holds something else at the request's key than a record of it: the wallet can't tell,
/// and its user is warned as where no file could be read.
#[tokio::test]
async fn test_history_file_without_a_record_of_its_key_leaves_the_doubt() {
    let (w, _shop, mut wallet) = day_0().await;
    let sent = Sent::new(&w, "paid", None);
    sent.comes_to(&w, &mut wallet).await;
    by_hand(&w, &mut wallet, &sent.request).await.unwrap();
    let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
    let target = Side::Payer.record(&sent.natural_key());
    mover.overwrite(&target, br#"{"v":1}"#);
    w.clock.advance_ms(MONTH_MS);
    mover.run(&[sent.payer_record(&mover)]);
    let mut later = w.wallet("later").await;
    sent.comes_to(&w, &mut later).await;
    doubt(by_hand(&w, &mut later, &sent.request).await);
    assert_eq!(payments(&w), 1);
}

/// The wallet that marked the request for payment by hand is lost with the provider, after the
/// record moved. The tablet brings its copy without the mark. Once its user is about to pay, the
/// record gets the mark from the file.
#[tokio::test]
async fn test_history_loss_mark_in_a_file_joins_the_record_here() {
    let (w, _shop, mut wallet) = day_0().await;
    let mut tablet = w.wallet("tablet").await;
    let sent = Sent::new(&w, "marked", None);
    sent.comes_to(&w, &mut wallet).await;
    read(&mut tablet).await;
    let mut mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
    let record = sent.payer_record(&mover);
    changed(&w, &mover, &sent, |record| record.manual_only = true);
    w.clock.advance_ms(MONTH_MS);
    mover.run(&[record]);
    drop(wallet);
    mover.goes_on_at(declare_loss(&w), w.clock.now_ms());
    follow_loss(&mut tablet).await;
    let marked = || json(&mover.value(&record.0).unwrap())["manual_only"] == true;
    assert!(!marked());
    idle(&w, &mut tablet).await;
    assert!(!pays_by_itself(&mut tablet, &sent.request).await);
    doubt(by_hand(&w, &mut tablet, &sent.request).await);
    assert!(marked());
    assert_eq!(payments(&w), 0);
}

/// Alice cancelled a subscription, and its record moved. The request comes again to a wallet
/// without the folder, whose user accepts it: nobody could tell of the cancellation. A wallet with
/// the folder finds it before its user pays a period, refuses the payment and writes the
/// cancellation into the record (Paykit spec 6.1, "Here counts").
#[tokio::test]
async fn test_history_stop_behind_a_manual_acceptance_refuses_each_period() {
    let (w, mut shop, mut wallet) = day_0().await;
    let mut plan = monthly();
    plan.proposal_expires_at_ms = None;
    let (request, _) = subscribed_to(&w, &mut shop, &mut wallet, plan).await;
    wallet.cancel_request(&request, None).await.unwrap();
    let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
    let natural = natural_key::request_record(&request.payee, &request.request_hash);
    let record = mover.key(&natural);
    let asked = asked(&w, &mover, &record);
    w.clock.advance_ms(MONTH_MS);
    mover.run(&[(record, 0)]);
    drop(wallet);

    let own = NoFolder::of(&w);
    own.says(Folder::NotApproved);
    let mut without = wallet_at(&w, "without", Arc::clone(&own)).await;
    w.deliver(&w.bob, "shop", &w.alice, &[without.app_id()], &asked);
    read(&mut without).await;
    looks_up(&own, &mut without, &request).await;
    without.accept_subscription(&request).await.unwrap();

    let mut with = w.wallet("with").await;
    read(&mut with).await;
    let itself = by_policy(&mut with, &request, february()).await;
    assert!(itself.is_err(), "{itself:?}");
    let options = PayOptions::default();
    let paid = by_user(&*w.homeserver, &mut with, &request, february(), options).await;
    let refused = paid.unwrap_err().refusal().cloned();
    assert_eq!(refused, Some(Refusal::Cancelled));
    let held = json(&mover.value(&record).unwrap());
    assert!(!held["cancellation"].is_null());
    assert_eq!(payments(&w), 0);
}

/// The signed request that the record at `key` holds.
fn asked(w: &World, mover: &Mover, key: &[u8; 32]) -> MessagePlaintext {
    let held = mover.value(key).unwrap();
    let held = ActivityRecord::read(&held, &w.alice_id(), ActivitySide::Payer).unwrap();
    held.request.unwrap().plaintext().clone()
}

/// What a wallet does before its user accepts `request`.
async fn looks_up(own: &NoFolder, wallet: &mut Paykit, request: &RequestRef) {
    works(own, wallet, HistoryWork::before(*request, None)).await;
}

/// The part of the index with the subscription's time is lost, so no wallet will ever tell
/// whether it was stopped. After a provider loss its user's confirmation alone decides, and its
/// later periods are paid by themselves (Paykit spec 6.1, "Automatic payments").
#[tokio::test]
async fn test_history_loss_subscription_goes_on_where_that_part_of_the_index_is_lost() {
    let (w, mut shop, mut wallet) = day_0().await;
    let other = Sent::new(&w, "other", None);
    other.comes_to(&w, &mut wallet).await;
    by_hand(&w, &mut wallet, &other.request).await.unwrap();
    let mut plan = monthly();
    plan.proposal_expires_at_ms = None;
    let (request, _) = subscribed_to(&w, &mut shop, &mut wallet, plan).await;
    let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
    let moved = other.payer_record(&mover);
    w.clock.set_ms(january().starts_at + MOVES_AFTER_MS);
    mover.run(&[moved]);
    mover.lose_part(&moved.0, w.clock.now_ms());
    read(&mut wallet).await;
    declare_loss(&w);
    follow_loss(&mut wallet).await;
    wallet.finish_restore().await.unwrap();
    idle(&w, &mut wallet).await;
    let paid = confirmed_by_january(&*w.homeserver, &mut wallet, &request).await;
    assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
    w.clock.set_ms(february().starts_at + 5 * DAY_MS);
    read(&mut wallet).await;
    let paid = by_policy(&mut wallet, &request, february()).await;
    assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
    assert_eq!(payments(&w), 3);
}
