//! Billing Periods, whose records move one by one while their subscription goes on, and the
//! request's own record once it ended (Paykit spec 6.1, 8.2).

use std::sync::Arc;

use paykit_lib::derive::natural_key;
use paykit_lib::periods::PeriodRef;
use paykit_lib::records::{ActivityRecord, ActivitySide};
use paykit_lib::AttemptId;
use paykit_sdk::{HistoryWork, PayOptions, PayOutcome, PayeeStatus, Paykit, Refusal, RequestRef};
use pubky_dispatch_client::app::HistoryHomeserver;
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::testing::ScriptedDispatch;
use pubky_dispatch_core::message::MessagePlaintext;
use pubky_dispatch_core::ops::OpKind;
use pubky_dispatch_core::records::DAY_MS;
use pubky_dispatch_core::time::rfc3339;

use super::format::{Kind, Side};
use super::mover::{json, Dated, Mover, MOVES_AFTER_MS};
use super::payee::{credits, credits_no_more};
use super::payer::renew_shop;
use super::{
    a_month_on, day_0, doubt, idle, idle_at, payments, read, wallet_at, works, Folder, NoFolder,
    Sent, MONTH_MS,
};
use crate::common::{FinishRestore, World};
use crate::credit_once::selling;
use crate::period_payments::{
    by_policy, details, february, january, march, monthly, period_natural, subscribed_to,
};
use crate::periods::period_proof_for_attempt;
use crate::provider_loss::{declare_loss, doubt_of, follow_loss};

/// The user pays `period` of `request` by hand, with `homeserver` for the user's.
pub(super) async fn by_user(
    homeserver: &dyn HistoryHomeserver,
    app: &mut Paykit,
    request: &RequestRef,
    period: PeriodRef,
    options: PayOptions,
) -> paykit_sdk::Result<PayOutcome> {
    works(homeserver, app, HistoryWork::before(*request, Some(period))).await;
    crate::period_payments::by_user(app, request, period, options).await
}

/// The record of `period`, dated by the end of its automatic window, as nothing ends it sooner.
pub(super) fn record(mover: &Mover, request: &RequestRef, period: PeriodRef) -> Dated {
    (mover.key(&period_natural(request, period)), period.ends_at)
}

/// The id of the batch that last wrote `key` at `dispatch`.
fn batch_of(dispatch: &ScriptedDispatch, key: &[u8; 32]) -> [u8; 16] {
    let writes = dispatch.applied();
    let last = writes.iter().rev().find(|op| match &op.body().kind {
        OpKind::RecordPut(put) => put.key == *key,
        _ => false,
    });
    last.unwrap().body().batch.id
}

/// January's record moves in March, and the wallet goes on paying the subscription by itself.
#[tokio::test]
async fn test_history_moved_period_leaves_its_subscription_as_it_was() {
    let (w, mut shop, mut wallet) = day_0().await;
    let (request, _) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
    let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
    for period in [january(), february()] {
        w.clock.set_ms(period.starts_at + DAY_MS);
        read(&mut wallet).await;
        let paid = by_policy(&mut wallet, &request, period).await;
        assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
    }
    w.clock.set_ms(january().ends_at + MOVES_AFTER_MS);
    mover.run(&[record(&mover, &request, january())]);
    read(&mut wallet).await;
    let paid = by_policy(&mut wallet, &request, march()).await;
    assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
    assert_eq!(payments(&w), 3);
}

/// A wallet that joins after the service forgot January's claim can't pay it again: its file has
/// the proof. Without the file the user is told that it may be paid.
#[tokio::test]
async fn test_history_moved_period_is_never_paid_again() {
    for readable in [true, false] {
        let (w, mut shop, mut wallet) = day_0().await;
        let (request, _) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
        let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
        let paid = by_policy(&mut wallet, &request, january()).await;
        assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
        w.clock.set_ms(january().ends_at + MOVES_AFTER_MS);
        let january_record = record(&mover, &request, january());
        mover.run(&[january_record]);
        if !readable {
            let file = mover.files_of(&mover.root().unwrap(), &january_record.0)[0];
            mover.lose(Kind::Records, &file);
        }
        w.clock.advance_ms(400 * DAY_MS);
        renew_shop(&w);
        let mut later = w.wallet("later").await;
        read(&mut later).await;
        let itself = by_policy(&mut later, &request, january()).await;
        assert!(itself.is_err(), "{itself:?}");
        let by_hand = by_user(
            &*w.homeserver,
            &mut later,
            &request,
            january(),
            PayOptions::default(),
        )
        .await;
        let refused = by_hand.unwrap_err().refusal().unwrap().clone();
        match readable {
            true => assert_eq!(refused, Refusal::AlreadyPaid),
            false => {
                doubt(Err(refused));
            }
        }
        assert_eq!(payments(&w), 1);
    }
}

/// January was paid and moved, and then the provider is lost with the wallet that paid it. The
/// tablet, off since before the payment, brings the subscription alone, and doesn't pay January
/// again.
#[tokio::test]
async fn test_history_loss_moved_period_is_never_paid_again() {
    let (w, mut shop, mut wallet) = day_0().await;
    let mut tablet = w.wallet("tablet").await;
    let (request, _) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
    read(&mut tablet).await;
    let paid = by_policy(&mut wallet, &request, january()).await;
    assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
    let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
    w.clock.set_ms(january().ends_at + MOVES_AFTER_MS);
    mover.run(&[record(&mover, &request, january())]);
    drop(wallet);
    declare_loss(&w);
    follow_loss(&mut tablet).await;
    let by_itself = by_policy(&mut tablet, &request, january()).await;
    assert!(by_itself.is_err(), "{by_itself:?}");
    idle(&w, &mut tablet).await;
    let by_itself = by_policy(&mut tablet, &request, january()).await;
    assert!(by_itself.is_err(), "{by_itself:?}");
    let by_hand = by_user(
        &*w.homeserver,
        &mut tablet,
        &request,
        january(),
        PayOptions::default(),
    )
    .await;
    let refused = by_hand.unwrap_err().refusal().cloned();
    assert_eq!(refused, Some(Refusal::AlreadyPaid));
    assert_eq!(payments(&w), 1);
}

/// The same, but the Homeserver was set back as well, to an index from before January moved, or to
/// nothing. The user sees that January may be paid, before and after the tablet read the folder.
#[tokio::test]
async fn test_history_loss_folder_set_back_leaves_a_paid_period_in_doubt() {
    for older_index in [true, false] {
        let (w, mut shop, mut wallet) = day_0().await;
        let mut tablet = w.wallet("tablet").await;
        let (request, _) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
        read(&mut tablet).await;
        let paid = by_policy(&mut wallet, &request, january()).await;
        assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
        let other = Sent::new(&w, "other", Some(w.clock.now_ms() + DAY_MS));
        other.comes_to(&w, &mut wallet).await;
        let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
        w.clock.set_ms(january().ends_at + MOVES_AFTER_MS);
        mover.run(&[other.payer_record(&mover)]);
        let before = mover.root().filter(|_| older_index);
        mover.run(&[record(&mover, &request, january())]);
        mover.set_back(before);
        drop(wallet);
        declare_loss(&w);
        follow_loss(&mut tablet).await;
        for _ in 0..2 {
            let itself = by_policy(&mut tablet, &request, january()).await;
            assert!(itself.is_err(), "{itself:?}");
            let options = PayOptions::default();
            let by_hand = by_user(&*w.homeserver, &mut tablet, &request, january(), options);
            let seen = doubt_of(&by_hand.await);
            assert!(seen.before_loss.is_some(), "{older_index}");
            idle(&w, &mut tablet).await;
        }
        assert_eq!(payments(&w), 1);
    }
}

/// Nobody paid January, which has no deadline. Where no index lists it the user pays it with no
/// warning, and where the wallet can't tell over the doubt. With a deadline of its own that is
/// still to come it never moved, and needs no look-up (Paykit spec 6.1, "Not here").
#[tokio::test]
async fn test_history_unpaid_period_without_a_deadline_is_looked_up_by_hand() {
    for (folder, deadline) in [
        (Folder::There, false),
        (Folder::NotApproved, false),
        (Folder::NotApproved, true),
    ] {
        let (w, mut shop, mut wallet) = day_0().await;
        let mut draft = monthly();
        if deadline {
            draft = draft.with_period_deadline_s(120 * DAY_MS / 1_000);
        }
        let (request, _) = subscribed_to(&w, &mut shop, &mut wallet, draft).await;
        a_month_on(&w, &mut wallet).await;
        w.clock.set_ms(january().ends_at + MOVES_AFTER_MS);
        let own = NoFolder::of(&w);
        own.says(folder);
        let mut later = wallet_at(&w, "later", Arc::clone(&own)).await;
        idle_at(&*own, &mut later).await;
        let itself = by_policy(&mut later, &request, january()).await;
        assert!(itself.is_err(), "{itself:?}");
        let mut options = PayOptions::default();
        if folder == Folder::NotApproved && !deadline {
            let seen = by_user(&*own, &mut later, &request, january(), options.clone()).await;
            options = options.with_may_be_paid_confirmed(doubt_of(&seen));
        }
        let paid = by_user(&*own, &mut later, &request, january(), options).await;
        assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
        assert_eq!(payments(&w), 1);
    }
}

/// The inbox took a subscription in time, and the phone read it a month later. Its periods are
/// paid by themselves from then on, as when it is read on time.
#[tokio::test]
async fn test_history_subscription_read_late_is_paid_by_itself() {
    let (w, mut shop, mut wallet) = day_0().await;
    let mut phone = w.wallet("phone").await;
    let open_until = february().ends_at;
    let draft = monthly().with_proposal_expires_at_ms(open_until);
    let sent = shop.send_request(w.alice_id(), draft).await.unwrap();
    let request = sent.request.unwrap();
    let _mover = a_month_on(&w, &mut wallet).await;
    read(&mut phone).await;
    phone.accept_subscription(&request).await.unwrap();
    let paid = by_policy(&mut phone, &request, february()).await;
    assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
    assert_eq!(payments(&w), 1);
}

/// A subscription comes again a month on, and may be one that moved, so no period of it is paid
/// by itself, also once its user accepted it. The period that is due then is paid by hand: with
/// no warning where no index lists the request, and over the doubt where the wallet can't tell
/// (Paykit spec 6.1, "Here counts").
#[tokio::test]
async fn test_history_subscription_accepted_late_is_looked_up_for_its_periods() {
    for folder in [Folder::There, Folder::NotApproved] {
        let w = World::new();
        let _shop = w.shop().await;
        let own = NoFolder::of(&w);
        own.says(folder);
        let mut wallet = wallet_at(&w, "wallet", Arc::clone(&own)).await;
        let from = rfc3339(january().starts_at);
        let body = serde_json::json!({
            "amount": { "asset": "btc", "value": "1" },
            "payment_reference": "plan-1",
            "proposal_expires_at": null,
            "payment_endpoints": { "btc-lightning-bolt11": "lnbc1invoice" },
            "recurrence": {
                "every": 1, "unit": "month", "anchor": from, "starts_at": from, "ends_at": null
            }
        });
        let body = body.as_object().unwrap().clone();
        let kind = "paykit.payment_request";
        let sent = w.sign_as(&w.bob, "shop", &w.alice, kind, Vec::new(), body);
        let request = RequestRef {
            payee: w.bob_id(),
            request_hash: sent.hash(),
        };
        let _mover = a_month_on(&w, &mut wallet).await;
        w.deliver(&w.bob, "shop", &w.alice, &[wallet.app_id()], &sent);
        read(&mut wallet).await;
        wallet.accept_subscription(&request).await.unwrap();
        let itself = by_policy(&mut wallet, &request, february()).await;
        assert!(itself.is_err(), "{itself:?}");
        let mut options = PayOptions::default();
        if folder == Folder::NotApproved {
            let seen = by_user(&*own, &mut wallet, &request, february(), options.clone()).await;
            options = options.with_may_be_paid_confirmed(doubt_of(&seen));
        }
        let paid = by_user(&*own, &mut wallet, &request, february(), options).await;
        assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
        assert_eq!(payments(&w), 1);
    }
}

/// Alice cancelled a subscription that could be accepted at any time, and its record moved. When
/// the request comes again, the file says so, and nobody accepts it a second time.
#[tokio::test]
async fn test_history_moved_subscription_is_not_accepted_again() {
    let (w, mut shop, mut wallet) = day_0().await;
    let mut plan = monthly();
    plan.proposal_expires_at_ms = None;
    let (request, _) = subscribed_to(&w, &mut shop, &mut wallet, plan).await;
    wallet.cancel_request(&request, None).await.unwrap();
    let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
    let natural = natural_key::request_record(&request.payee, &request.request_hash);
    let record = mover.key(&natural);
    let held = mover.value(&record).unwrap();
    let held = ActivityRecord::read(&held, &w.alice_id(), ActivitySide::Payer).unwrap();
    let asked = held.request.unwrap().plaintext().clone();
    w.clock.advance_ms(MONTH_MS);
    mover.run(&[(record, 0)]);
    let mut later = w.wallet("later").await;
    w.deliver(&w.bob, "shop", &w.alice, &[later.app_id()], &asked);
    read(&mut later).await;
    works(
        &*w.homeserver,
        &mut later,
        HistoryWork::before(request, None),
    )
    .await;
    let accepted = later.accept_subscription(&request).await;
    let refused = accepted.unwrap_err().refusal().cloned();
    assert_eq!(refused, Some(Refusal::Cancelled));
}

/// A subscription from before a provider loss, which the user went on with, is paid by itself for
/// a period that starts after the loss. A wallet without the Homeserver folder does the same: its
/// user was told that the subscription may have been cancelled.
#[tokio::test]
async fn test_history_loss_subscription_goes_on_once_its_user_confirmed_it() {
    for folder in [Folder::There, Folder::NotApproved] {
        let w = World::new();
        let mut shop = w.shop().await;
        let own = NoFolder::of(&w);
        own.says(folder);
        let mut wallet = wallet_at(&w, "wallet", Arc::clone(&own)).await;
        let (request, _) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
        w.clock.advance_ms(60_000);
        declare_loss(&w);
        let until = follow_loss(&mut wallet).await;
        assert!(until < february().starts_at);
        wallet.finish_restore().await.unwrap();
        idle_at(&*own, &mut wallet).await;
        let paid = confirmed_by_january(&*own, &mut wallet, &request).await;
        assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
        w.clock.set_ms(february().starts_at + DAY_MS);
        read(&mut wallet).await;
        let paid = by_policy(&mut wallet, &request, february()).await;
        assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
        assert_eq!(payments(&w), 2);
    }
}

/// The user of a wallet that a provider loss left behind pays January by hand, having seen that it
/// may be paid already, and so goes on with the subscription.
pub(super) async fn confirmed_by_january(
    homeserver: &dyn HistoryHomeserver,
    wallet: &mut Paykit,
    request: &RequestRef,
) -> paykit_sdk::Result<PayOutcome> {
    let options = PayOptions::default();
    let seen = by_user(homeserver, wallet, request, january(), options.clone()).await;
    let Err(error) = &seen else { return seen };
    let Some(Refusal::MayBePaid { .. }) = error.refusal() else {
        return seen;
    };
    let options = options.with_may_be_paid_confirmed(doubt_of(&seen));
    by_user(homeserver, wallet, request, january(), options).await
}

/// The subscription was cancelled and its record moved. After a provider loss the tablet, off since
/// before the cancellation, brings it back as it was. The file says that it is cancelled: nothing
/// is paid, whatever the user confirms, and the record gets the cancellation.
#[tokio::test]
async fn test_history_loss_moved_cancellation_stops_its_subscription() {
    let (w, mut shop, mut wallet) = day_0().await;
    let mut tablet = w.wallet("tablet").await;
    let (request, sale) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
    read(&mut tablet).await;
    shop.cancel_sent_request(&sale, None).await.unwrap();
    read(&mut wallet).await;
    let mut mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
    let natural = natural_key::request_record(&request.payee, &request.request_hash);
    let record = mover.key(&natural);
    w.clock.set_ms(january().ends_at + MOVES_AFTER_MS);
    mover.run(&[(record, 0)]);
    drop(wallet);
    mover.goes_on_at(declare_loss(&w), w.clock.now_ms());
    follow_loss(&mut tablet).await;
    tablet.finish_restore().await.unwrap();
    assert!(mover.holds(&record));
    idle(&w, &mut tablet).await;
    let paid = confirmed_by_january(&*w.homeserver, &mut tablet, &request).await;
    let refused = paid.unwrap_err().refusal().cloned();
    assert_eq!(refused, Some(Refusal::Cancelled));
    let itself = by_policy(&mut tablet, &request, march()).await;
    assert!(itself.is_err(), "{itself:?}");
    idle(&w, &mut tablet).await;
    let held = json(&mover.value(&record).unwrap());
    assert!(!held["cancellation"].is_null());
    assert_eq!(payments(&w), 0);
}

/// While the Homeserver doesn't answer, nobody knows whether the subscription was cancelled before
/// the loss, and no period is paid by itself. Once it answers that nothing moved they are.
#[tokio::test]
async fn test_history_loss_subscription_waits_for_the_homeserver() {
    let w = World::new();
    let mut shop = w.shop().await;
    let own = NoFolder::of(&w);
    own.says(Folder::Away);
    let mut wallet = wallet_at(&w, "wallet", Arc::clone(&own)).await;
    let (request, _) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
    w.clock.advance_ms(60_000);
    declare_loss(&w);
    follow_loss(&mut wallet).await;
    wallet.finish_restore().await.unwrap();
    let _seen = confirmed_by_january(&*own, &mut wallet, &request).await;
    w.clock.set_ms(february().starts_at + DAY_MS);
    read(&mut wallet).await;
    let itself = by_policy(&mut wallet, &request, february()).await;
    assert!(itself.is_err(), "{itself:?}");
    own.says(Folder::There);
    idle_at(&*own, &mut wallet).await;
    let _paid = confirmed_by_january(&*own, &mut wallet, &request).await;
    let paid = by_policy(&mut wallet, &request, february()).await;
    assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
    assert_eq!(payments(&w), 2);
}

/// The shop sends the details of `period` to alice, who pays at them, each period in an attempt
/// of its own. Returns her proof, which the shop gets when a test delivers it.
pub(super) async fn proof_of(
    w: &World,
    shop: &mut Paykit,
    request: &RequestRef,
    sale: &[u8; 32],
    period: PeriodRef,
) -> MessagePlaintext {
    w.clock.set_ms(period.starts_at + DAY_MS);
    let sent = details(period, "lnbc1invoice", period.ends_at);
    shop.send_period_details(sale, sent).await.unwrap();
    let mut attempt = [0; 16];
    attempt[..8].copy_from_slice(&period.starts_at.to_be_bytes());
    let attempt = AttemptId::from_bytes(attempt);
    let body = period_proof_for_attempt(w, shop.app_id(), period, attempt).await;
    let refs = vec![request.request_hash];
    w.sign_as(
        &w.alice,
        "wallet",
        &w.bob,
        "paykit.payment_proof",
        refs,
        body,
    )
}

/// A shop without January's record sends no details for it where its file says that it was paid,
/// or can't be read: alice would be asked for the money again. Where no file lists it, there never
/// was a record, and it sends them.
#[tokio::test]
#[ignore = "a late message or payment doesn't bring its moved record back yet"]
async fn test_history_moved_period_is_not_asked_for_again() {
    for (moved, readable) in [(true, true), (true, false), (false, true)] {
        let (w, mut shop, mut wallet) = day_0().await;
        let (request, sale) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
        let mover = Mover::join(&w, &w.bob, "mover", Side::Payee(None), &shop);
        let paid = match moved {
            true => january(),
            false => february(),
        };
        let proof = proof_of(&w, &mut shop, &request, &sale, paid).await;
        w.deliver(&w.alice, "wallet", &w.bob, &[shop.app_id()], &proof);
        read(&mut shop).await;
        let paid = record(&mover, &request, paid);
        credits(&mut shop, &paid.0).await;
        w.clock.set_ms(february().ends_at + MOVES_AFTER_MS);
        mover.run(&[paid]);
        if !readable {
            let file = mover.files_of(&mover.root().unwrap(), &paid.0)[0];
            mover.lose(Kind::Records, &file);
        }
        renew_shop(&w);
        let mut till = w.join(&w.bob, "till", selling()).await;
        let sent = details(january(), "lnbc2invoice", w.clock.now_ms() + DAY_MS);
        let sent = till.send_period_details(&sale, sent).await;
        assert_eq!(sent.is_ok(), !moved, "{readable}: {sent:?}");
        assert_eq!(mover.holds(&record(&mover, &request, january()).0), !moved);
    }
}

/// Alice paid January, of which the shop never had a record: no index lists it, and its request is
/// here or moved in its turn. The shop opens the period, credits the proof once, and brings the
/// request back with it.
#[tokio::test]
#[ignore = "a late message or payment doesn't bring its moved record back yet"]
async fn test_history_late_proof_opens_a_period_that_never_had_a_record() {
    for ended in [false, true] {
        let (w, mut shop, mut wallet) = day_0().await;
        let (request, sale) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
        let mover = Mover::join(&w, &w.bob, "mover", Side::Payee(None), &shop);
        let paid = proof_of(&w, &mut shop, &request, &sale, february()).await;
        let attempt = AttemptId::from_bytes([9; 16]);
        let body = period_proof_for_attempt(&w, shop.app_id(), january(), attempt).await;
        let refs = vec![request.request_hash];
        let kind = "paykit.payment_proof";
        let late = w.sign_as(&w.alice, "wallet", &w.bob, kind, refs, body);
        w.deliver(&w.alice, "wallet", &w.bob, &[shop.app_id()], &paid);
        read(&mut shop).await;
        let [january, february] = [january(), february()].map(|one| record(&mover, &request, one));
        credits(&mut shop, &february.0).await;
        let mut moving = vec![february];
        if ended {
            shop.cancel_sent_request(&sale, None).await.unwrap();
            moving.push((sale, 0));
        }
        w.clock.set_ms(february.1 + MOVES_AFTER_MS);
        mover.run(&moving);
        renew_shop(&w);
        let mut till = w.join(&w.bob, "till", selling()).await;
        w.deliver(&w.alice, "wallet", &w.bob, &[till.app_id()], &late);
        read(&mut till).await;
        idle(&w, &mut till).await;
        assert!(mover.holds(&january.0) && mover.holds(&sale));
        assert!(!mover.holds(&february.0), "a credited period came back");
        let receipt = credits(&mut till, &january.0).await;
        credits_no_more(&mut till, &january.0, &receipt).await;
    }
}

/// Alice's late proof for January, whose unpaid record moved: it comes back, together with the
/// request where that moved too, and is credited once. The request's other periods stay in
/// their file, and none of them is credited again.
#[tokio::test]
#[ignore = "a late message or payment doesn't bring its moved record back yet"]
async fn test_history_late_proof_brings_its_period_back_with_the_request() {
    for ended in [false, true] {
        let (w, mut shop, mut wallet) = day_0().await;
        let (request, sale) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
        let mover = Mover::join(&w, &w.bob, "mover", Side::Payee(None), &shop);
        let mut proofs = Vec::new();
        for period in [january(), february()] {
            proofs.push(proof_of(&w, &mut shop, &request, &sale, period).await);
        }
        // February is paid in time and credited; January's proof hasn't come.
        w.deliver(&w.alice, "wallet", &w.bob, &[shop.app_id()], &proofs[1]);
        read(&mut shop).await;
        let [january, february] = [january(), february()].map(|one| record(&mover, &request, one));
        let theirs = credits(&mut shop, &february.0).await;
        let mut moving = vec![january, february];
        if ended {
            shop.cancel_sent_request(&sale, None).await.unwrap();
            let natural = natural_key::request_record(&request.payee, &request.request_hash);
            assert_eq!(mover.key(&natural), sale);
            moving.push((sale, 0));
        }
        w.clock.set_ms(february.1 + MOVES_AFTER_MS);
        mover.run(&moving);
        renew_shop(&w);
        let mut till = w.join(&w.bob, "till", selling()).await;
        for proof in &proofs {
            w.deliver(&w.alice, "wallet", &w.bob, &[till.app_id()], proof);
            read(&mut till).await;
            idle(&w, &mut till).await;
        }
        assert!(mover.holds(&january.0) && mover.holds(&sale));
        assert!(!mover.holds(&february.0), "a credited period came back");
        if ended {
            let dispatch = w.bob.dispatch();
            assert_eq!(batch_of(dispatch, &january.0), batch_of(dispatch, &sale));
        }
        let ours = credits(&mut till, &january.0).await;
        for (credited, receipt) in [(&january.0, ours), (&february.0, theirs)] {
            credits_no_more(&mut till, credited, &receipt).await;
        }
        let shown = till.payee_activity().await.unwrap();
        let shown = shown.iter().find(|one| one.record == sale).unwrap();
        assert_ne!(shown.status, PayeeStatus::Requested);
    }
}
