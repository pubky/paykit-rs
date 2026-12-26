//! Billing Periods, whose records move one by one while the record of their subscription stays
//! (Paykit spec 6.1, 8.2).

use std::sync::Arc;

use paykit_lib::derive::natural_key;
use paykit_lib::periods::PeriodRef;
use paykit_lib::records::{ActivityRecord, ActivitySide};
use paykit_lib::AttemptId;
use paykit_sdk::{
    HistoryWork, PayOptions, PayOutcome, Paykit, ReceiptDetails, Refusal, RequestRef,
};
use pubky_dispatch_client::app::{HistoryHomeserver, UserConfirmed};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_core::message::MessagePlaintext;
use pubky_dispatch_core::records::DAY_MS;
use pubky_dispatch_core::time::rfc3339;

use super::format::{Kind, Side};
use super::mover::{json, Dated, Mover, MOVES_AFTER_MS};
use super::payee::{credits, credits_no_more, Sale};
use super::payer::renew_shop;
use super::{
    a_month_on, day_0, idle, idle_at, payments, read, wallet_at, works, Folder, NoFolder, Sent,
    MONTH_MS,
};
use crate::common::{FinishRestore, World};
use crate::credit_once::selling;
use crate::paid_twice::told;
use crate::period_payments::{
    by_policy, details, february, january, march, monthly, period_natural, subscribed_to,
};
use crate::periods::period_proof_for_attempt;
use crate::provider_loss::{declare_loss, doubt_of, follow_loss};
use crate::stored::kept;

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

/// The record of `period` moves once the record of `request` notes it as paid.
pub(super) fn moves(mover: &Mover, request: &RequestRef, period: PeriodRef) {
    mover.note(&natural_of(request), &[period]);
    mover.run(&[record(mover, request, period)]);
}

fn natural_of(request: &RequestRef) -> Vec<u8> {
    natural_key::request_record(&request.payee, &request.request_hash)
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
    moves(&mover, &request, january());
    read(&mut wallet).await;
    let paid = by_policy(&mut wallet, &request, march()).await;
    assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
    assert_eq!(payments(&w), 3);
}

/// A wallet that joins after the service forgot January's claim can't pay it again: the record of
/// its request notes it. The wallet asks the Homeserver nothing for that.
#[tokio::test]
async fn test_history_moved_period_is_never_paid_again() {
    let (w, mut shop, mut wallet) = day_0().await;
    let (request, _) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
    let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
    let paid = by_policy(&mut wallet, &request, january()).await;
    assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
    w.clock.set_ms(january().ends_at + MOVES_AFTER_MS);
    moves(&mover, &request, january());
    w.clock.advance_ms(400 * DAY_MS);
    renew_shop(&w);
    let own = NoFolder::of(&w);
    let mut later = wallet_at(&w, "later", Arc::clone(&own)).await;
    read(&mut later).await;
    let itself = by_policy(&mut later, &request, january()).await;
    assert!(itself.is_err(), "{itself:?}");
    let options = PayOptions::default();
    let by_hand = by_user(&*own, &mut later, &request, january(), options).await;
    let refused = by_hand.unwrap_err().refusal().cloned();
    assert_eq!(refused, Some(Refusal::AlreadyPaid));
    assert_eq!(payments(&w), 1);
    assert!(!own.asked());
}

/// An app of a later version moved January without a note. A wallet that joins later meets the
/// delete when it is asked to pay, and then looks the record up: its file has the proof. Without
/// the file the user is told that January may be paid.
#[tokio::test]
async fn test_history_period_moved_without_a_note_is_looked_up() {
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
        let options = PayOptions::default();
        let by_hand = by_user(&*w.homeserver, &mut later, &request, january(), options).await;
        if readable {
            let refused = by_hand.unwrap_err().refusal().cloned();
            assert_eq!(refused, Some(Refusal::AlreadyPaid));
        } else {
            assert!(doubt_of(&by_hand).may_be_moved);
        }
        assert_eq!(payments(&w), 1);
    }
}

/// January was paid and moved, and then the provider is lost with the wallet that paid it. The
/// tablet, off since before the payment, brings the subscription alone, without the note, and
/// doesn't pay January again.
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
    moves(&mover, &request, january());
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
        moves(&mover, &request, january());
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

/// Nobody paid January. The record of its request says so by not noting it, so the user pays it
/// with no warning and no look-up, also at a wallet that can't read the folder (Paykit spec 6.1,
/// "Not here").
#[tokio::test]
async fn test_history_unpaid_period_needs_no_look_up() {
    let (w, mut shop, mut wallet) = day_0().await;
    let (request, _) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
    a_month_on(&w, &mut wallet).await;
    w.clock.set_ms(january().ends_at + MOVES_AFTER_MS);
    let own = NoFolder::of(&w);
    let mut later = wallet_at(&w, "later", Arc::clone(&own)).await;
    read(&mut later).await;
    let itself = by_policy(&mut later, &request, january()).await;
    assert!(itself.is_err(), "{itself:?}");
    let options = PayOptions::default();
    let paid = by_user(&*own, &mut later, &request, january(), options).await;
    assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
    assert_eq!(payments(&w), 1);
    assert!(!own.asked());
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

/// The request of a subscription comes again once it is old. Its record is here, so nothing
/// changes: its periods are paid by themselves, at the wallet that accepted it and at a phone that
/// joined only now.
#[tokio::test]
async fn test_history_subscription_goes_on_when_its_request_comes_again() {
    let (w, mut shop, mut wallet) = day_0().await;
    let (request, _) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
    let reader = Mover::join(&w, &w.alice, "reader", Side::Payer, &wallet);
    let natural = natural_key::request_record(&request.payee, &request.request_hash);
    let held = reader.value(&reader.key(&natural)).unwrap();
    let held = ActivityRecord::read(&held, &w.alice_id(), ActivitySide::Payer).unwrap();
    let asked = held.request.unwrap().plaintext().clone();
    w.clock.advance_ms(MONTH_MS);
    let mut phone = w.wallet("phone").await;
    let apps = [wallet.app_id(), phone.app_id()];
    w.deliver(&w.bob, "shop", &w.alice, &apps, &asked);
    for (app, period) in [(&mut wallet, february()), (&mut phone, march())] {
        w.clock.set_ms(period.starts_at + DAY_MS);
        read(app).await;
        assert!(!app.request(&request).await.unwrap().manual_only);
        let paid = by_policy(app, &request, period).await;
        assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
    }
    assert_eq!(payments(&w), 2);
}

/// Bob signs a monthly subscription from january on, which can be accepted at any time.
fn open_plan(w: &World) -> (MessagePlaintext, RequestRef) {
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
    (sent, request)
}

/// Where nothing ever moved, a subscription that comes a month after its date is for its user all
/// the same. She accepts it and pays the period that is due with no warning, and nothing is looked
/// up; no period of it is paid by itself (Paykit spec 6.1, "A request that arrives").
#[tokio::test]
async fn test_history_old_subscription_is_paid_by_hand_where_nothing_ever_moved() {
    let w = World::new();
    let _shop = w.shop().await;
    let own = NoFolder::of(&w);
    let mut wallet = wallet_at(&w, "wallet", Arc::clone(&own)).await;
    let (sent, request) = open_plan(&w);
    w.clock.advance_ms(MONTH_MS);
    w.deliver(&w.bob, "shop", &w.alice, &[wallet.app_id()], &sent);
    read(&mut wallet).await;
    assert!(wallet.request(&request).await.unwrap().manual_only);
    wallet.accept_subscription(&request).await.unwrap();
    let itself = by_policy(&mut wallet, &request, february()).await;
    assert!(itself.is_err(), "{itself:?}");
    let options = PayOptions::default();
    let paid = by_user(&*own, &mut wallet, &request, february(), options).await;
    assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
    assert_eq!(payments(&w), 1);
    assert!(!own.asked());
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
        let (sent, request) = open_plan(&w);
        let _mover = a_month_on(&w, &mut wallet).await;
        w.deliver(&w.bob, "shop", &w.alice, &[wallet.app_id()], &sent);
        read(&mut wallet).await;
        wallet.accept_subscription(&request).await.unwrap();
        idle_at(&*own, &mut wallet).await;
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
async fn confirmed_by_january(
    homeserver: &dyn HistoryHomeserver,
    wallet: &mut Paykit,
    request: &RequestRef,
) -> paykit_sdk::Result<PayOutcome> {
    let options = PayOptions::default();
    let seen = by_user(homeserver, wallet, request, january(), options.clone()).await;
    let doubt = doubt_of(&seen);
    assert!(doubt.before_loss.is_some(), "{doubt:?}");
    let options = options.with_may_be_paid_confirmed(doubt);
    by_user(homeserver, wallet, request, january(), options).await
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

/// January's record moved unpaid. Alice's late proof brings it back with the details its file
/// holds, also to a till that knows the index when the service has forgotten the delete, and the
/// shop credits it once.
#[tokio::test]
async fn test_history_late_proof_brings_its_unpaid_period_back() {
    for forgotten in [false, true] {
        let (w, mut shop, mut wallet) = day_0().await;
        let (request, sale) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
        let mover = Mover::join(&w, &w.bob, "mover", Side::Payee(None), &shop);
        let proof = proof_of(&w, &mut shop, &request, &sale, january()).await;
        let moved = record(&mover, &request, january());
        w.clock.set_ms(moved.1 + MOVES_AFTER_MS);
        mover.run(&[moved]);
        renew_shop(&w);
        let mut till = w.join(&w.bob, "till", selling()).await;
        if forgotten {
            w.bob.dispatch().drop_record(&moved.0).unwrap();
            idle(&w, &mut till).await;
        }
        w.deliver(&w.alice, "wallet", &w.bob, &[till.app_id()], &proof);
        idle(&w, &mut till).await;
        assert!(mover.has_proof(&moved.0), "forgotten: {forgotten}");
        let held = json(&mover.value(&moved.0).unwrap());
        assert!(!held["period_details"].is_null(), "forgotten: {forgotten}");
        assert!(kept(&till, "pr/").await.is_empty());
        let receipt = credits(&mut till, &moved.0).await;
        credits_no_more(&mut till, &moved.0, &receipt).await;
    }
}

/// January's record moved unpaid, by an app of a later version, and a till keeps alice's late proof
/// while the Homeserver is away. Another app has credited January by then, and its request's record
/// notes it. The till reads that record again before it brings January's back, and leaves it: it
/// tells bob of a second payment (Paykit spec 6.1, "Not here").
#[tokio::test]
async fn test_history_late_proof_brings_no_period_back_that_was_noted_since() {
    let (w, mut shop, mut wallet) = day_0().await;
    let (request, sale) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
    let mover = Mover::join(&w, &w.bob, "mover", Side::Payee(None), &shop);
    // The shop's own details open January's record, unpaid.
    let proof = proof_of(&w, &mut shop, &request, &sale, january()).await;
    let moved = record(&mover, &request, january());
    let mut till = w.join(&w.bob, "till", selling()).await;
    read(&mut till).await;
    w.clock.set_ms(moved.1 + MOVES_AFTER_MS);
    mover.run(&[moved]);
    renew_shop(&w);
    w.deliver(&w.alice, "wallet", &w.bob, &[till.app_id()], &proof);
    read(&mut till).await;
    w.homeserver.set_down(true);
    idle(&w, &mut till).await;
    assert_eq!(kept(&till, "pr/").await.len(), 1);
    assert!(told(&w, &till).await.is_empty());
    mover.note(&natural_of(&request), &[january()]);
    w.homeserver.set_down(false);
    // It doesn't read its feed first, where the note is.
    works(&*w.homeserver, &mut till, HistoryWork::idle()).await;
    assert!(!mover.holds(&moved.0));
    assert!(kept(&till, "pr/").await.is_empty());
    assert_eq!(told(&w, &till).await, [moved.0]);
}

/// January was credited and noted when its record moved again, and the service has forgotten the
/// delete. Bob credits a second payment of it by hand at a till that knows only the index, its file
/// being lost, and hasn't read the note. The till reads that first, credits nothing and doesn't ask
/// him whether January may be credited (Paykit spec 6.1, "Not here").
#[tokio::test]
async fn test_history_note_is_read_before_a_period_is_credited_by_hand() {
    let (w, mut shop, mut wallet) = day_0().await;
    let (request, sale) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
    let mover = Mover::join(&w, &w.bob, "mover", Side::Payee(None), &shop);
    // The shop's own details open January's record, unpaid.
    let proof = proof_of(&w, &mut shop, &request, &sale, january()).await;
    let moved = record(&mover, &request, january());
    w.clock.set_ms(moved.1 + MOVES_AFTER_MS);
    mover.run(&[moved]);
    let file = mover.files_of(&mover.root().unwrap(), &moved.0)[0];
    mover.lose(Kind::Records, &file);
    renew_shop(&w);
    let mut till = w.join(&w.bob, "till", selling()).await;
    w.bob.dispatch().drop_record(&moved.0).unwrap();
    idle(&w, &mut till).await;
    w.deliver(&w.alice, "wallet", &w.bob, &[till.app_id()], &proof);
    idle(&w, &mut till).await;
    assert_eq!(kept(&till, "pr/").await.len(), 1);
    mover.note(&natural_of(&request), &[january()]);
    let credit = till.confirm_payment(&moved.0).await;
    assert!(matches!(credit, Ok(None)), "{credit:?}");
}

/// A proof that names January with another end is of no Billing Period of the request. It comes to a
/// till that has read January's file and gets the request's record only then: it has no effect, and
/// doesn't bring January's record back either (Paykit wire 4.4).
#[tokio::test]
async fn test_history_late_proof_of_a_wrong_period_brings_none_back() {
    let (w, mut shop, mut wallet) = day_0().await;
    let (request, sale) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
    let mover = Mover::join(&w, &w.bob, "mover", Side::Payee(None), &shop);
    // The shop's own details open January's record, unpaid.
    let _proof = proof_of(&w, &mut shop, &request, &sale, january()).await;
    let wrong = PeriodRef {
        ends_at: january().ends_at + DAY_MS,
        ..january()
    };
    let attempt = AttemptId::from_bytes([9; 16]);
    let body = period_proof_for_attempt(&w, shop.app_id(), wrong, attempt).await;
    let (kind, refs) = ("paykit.payment_proof", vec![request.request_hash]);
    let proof = w.sign_as(&w.alice, "wallet", &w.bob, kind, refs, body);
    let moved = record(&mover, &request, january());
    let subscription = mover.value(&sale).unwrap();
    w.clock.set_ms(moved.1 + MOVES_AFTER_MS);
    mover.run(&[moved, (sale, 0)]);
    renew_shop(&w);
    let mut till = w.join(&w.bob, "till", selling()).await;
    w.deliver(&w.alice, "wallet", &w.bob, &[till.app_id()], &proof);
    idle(&w, &mut till).await;
    assert_eq!(kept(&till, "pr/").await.len(), 1);
    let target = Side::Payee(None).record(&natural_of(&request));
    mover.overwrite(&target, &subscription);
    idle(&w, &mut till).await;
    assert!(!mover.holds(&moved.0));
    assert!(kept(&till, "pr/").await.is_empty());
}

/// A proof that names no period pays none, and doesn't bring back the subscription's own record
/// either, which is joined by rules of its own.
#[tokio::test]
async fn test_history_late_proof_without_a_period_brings_no_subscription_back() {
    let (w, mut shop, mut wallet) = day_0().await;
    let (request, sale) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
    let mover = Mover::join(&w, &w.bob, "mover", Side::Payee(None), &shop);
    let unnamed = Sale { request, at_ms: 0 }.paid(&w, &shop, 1).await;
    w.clock.advance_ms(MONTH_MS);
    mover.run(&[(sale, 0)]);
    let mut till = w.join(&w.bob, "till", selling()).await;
    w.deliver(&w.alice, "wallet", &w.bob, &[till.app_id()], &unnamed);
    idle(&w, &mut till).await;
    assert_eq!(kept(&till, "pr/").await.len(), 1);
    assert!(!mover.holds(&sale));
}

/// A shop without January's record sends no details for it where its file says that it was paid,
/// or can't be read: alice would be asked for the money again. Where no file lists it, there never
/// was a record, and it sends them.
#[tokio::test]
async fn test_history_moved_period_is_not_asked_for_again() {
    for (moved, readable, noted) in [
        (true, true, true),
        (true, false, true),
        (true, true, false),
        (true, false, false),
        (false, true, true),
    ] {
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
        let dated = record(&mover, &request, paid);
        credits(&mut shop, &dated.0).await;
        w.clock.set_ms(february().ends_at + MOVES_AFTER_MS);
        if noted {
            mover.note(&natural_of(&request), &[paid]);
        }
        mover.run(&[dated]);
        if !readable {
            let file = mover.files_of(&mover.root().unwrap(), &dated.0)[0];
            mover.lose(Kind::Records, &file);
        }
        renew_shop(&w);
        let mut till = w.join(&w.bob, "till", selling()).await;
        let sent = details(january(), "lnbc2invoice", w.clock.now_ms() + DAY_MS);
        idle(&w, &mut till).await;
        let sent = till.send_period_details(&sale, sent).await;
        assert_eq!(sent.is_ok(), !moved, "{readable} {noted}: {sent:?}");
        assert_eq!(mover.holds(&record(&mover, &request, january()).0), !moved);
    }
}

/// Alice paid January, of which the shop never had a record: that of its request, which notes
/// February, doesn't note it. The shop opens the period and credits the proof once.
#[tokio::test]
async fn test_history_late_proof_opens_a_period_that_never_had_a_record() {
    let (w, mut shop, mut wallet) = day_0().await;
    let (request, sale) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
    let mover = Mover::join(&w, &w.bob, "mover", Side::Payee(None), &shop);
    let paid = proof_of(&w, &mut shop, &request, &sale, february()).await;
    let late = second_proof(&w, &shop, &request).await;
    w.deliver(&w.alice, "wallet", &w.bob, &[shop.app_id()], &paid);
    read(&mut shop).await;
    credits(&mut shop, &record(&mover, &request, february()).0).await;
    w.clock.set_ms(february().ends_at + MOVES_AFTER_MS);
    moves(&mover, &request, february());
    renew_shop(&w);
    let mut till = w.join(&w.bob, "till", selling()).await;
    w.deliver(&w.alice, "wallet", &w.bob, &[till.app_id()], &late);
    idle(&w, &mut till).await;
    read(&mut till).await;
    let [january, february] = [january(), february()].map(|one| record(&mover, &request, one).0);
    assert!(mover.has_proof(&january));
    assert!(!mover.holds(&february), "a credited period came back");
    let receipt = credits(&mut till, &january).await;
    credits_no_more(&mut till, &january, &receipt).await;
}

/// Alice's proof of a payment for January that isn't [`proof_of`]'s.
async fn second_proof(w: &World, shop: &Paykit, request: &RequestRef) -> MessagePlaintext {
    let attempt = AttemptId::from_bytes([9; 16]);
    let body = period_proof_for_attempt(w, shop.app_id(), january(), attempt).await;
    let (kind, refs) = ("paykit.payment_proof", vec![request.request_hash]);
    w.sign_as(&w.alice, "wallet", &w.bob, kind, refs, body)
}

/// Whether `app` shows the period whose record is `record` paid, and credited.
async fn shown(app: &Paykit, record: &[u8; 32]) -> Option<(bool, bool)> {
    let sales = app.payee_activity().await.unwrap();
    let mut periods = sales.iter().flat_map(|sale| &sale.periods);
    let period = periods.find(|one| one.record == *record)?;
    Some((period.paid, period.credited))
}

/// January was paid twice and credited, and moved without a note. The second proof comes to the
/// tablet, which read the delete of a record it never had, while the Homeserver is away. Before its
/// user credits that by hand, the file is read, and nothing is credited (Paykit spec 6.1, "Here
/// counts").
#[tokio::test]
async fn test_history_kept_proof_of_a_period_is_looked_up_before_a_credit_by_hand() {
    let (w, mut shop, mut wallet) = day_0().await;
    let (request, sale) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
    let mover = Mover::join(&w, &w.bob, "mover", Side::Payee(None), &shop);
    let mut tablet = w.join(&w.bob, "tablet", selling()).await;
    read(&mut tablet).await;
    let first = proof_of(&w, &mut shop, &request, &sale, january()).await;
    let second = second_proof(&w, &shop, &request).await;
    w.deliver(&w.alice, "wallet", &w.bob, &[shop.app_id()], &first);
    read(&mut shop).await;
    let paid = record(&mover, &request, january());
    credits(&mut shop, &paid.0).await;
    w.clock.set_ms(february().ends_at + MOVES_AFTER_MS);
    mover.run(&[paid]);
    renew_shop(&w);
    w.deliver(&w.alice, "wallet", &w.bob, &[tablet.app_id()], &second);
    read(&mut tablet).await;
    w.homeserver.set_down(true);
    idle(&w, &mut tablet).await;
    assert_eq!(shown(&tablet, &paid.0).await, Some((true, false)));
    w.homeserver.set_down(false);
    let work = HistoryWork::before_credit(&paid.0);
    works(&*w.homeserver, &mut tablet, work).await;
    let seen = ReceiptDetails::new().with_maybe_credited_confirmed(UserConfirmed::new());
    let again = tablet.confirm_payment_with(&paid.0, seen).await;
    assert!(!matches!(again, Ok(Some(_))), "{again:?}");
    assert_eq!(told(&w, &tablet).await, [paid.0]);
    assert!(!mover.holds(&paid.0));
}

/// January was paid twice, and the second proof comes once its record has moved with the first
/// payment credited, which its request's record notes. The tablet's copy has the first proof, and
/// the till has no copy: both show January credited and tell bob at once, with his Homeserver away
/// (Paykit spec 6, "One message per role").
#[tokio::test]
async fn test_history_second_payment_of_a_moved_period_is_told() {
    let (w, mut shop, mut wallet) = day_0().await;
    let (request, sale) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
    let mover = Mover::join(&w, &w.bob, "mover", Side::Payee(None), &shop);
    let mut tablet = w.join(&w.bob, "tablet", selling()).await;
    let first = proof_of(&w, &mut shop, &request, &sale, january()).await;
    let second = second_proof(&w, &shop, &request).await;
    w.deliver(&w.alice, "wallet", &w.bob, &[shop.app_id()], &first);
    read(&mut shop).await;
    read(&mut tablet).await;
    let paid = record(&mover, &request, january());
    credits(&mut shop, &paid.0).await;
    w.clock.set_ms(february().ends_at + MOVES_AFTER_MS);
    moves(&mover, &request, january());
    renew_shop(&w);
    assert_eq!(shown(&tablet, &paid.0).await, Some((true, false)));
    read(&mut tablet).await;
    assert_eq!(shown(&tablet, &paid.0).await, Some((true, true)));
    let mut till = w.join(&w.bob, "till", selling()).await;
    for app in [&mut tablet, &mut till] {
        w.deliver(&w.alice, "wallet", &w.bob, &[app.app_id()], &first);
        read(app).await;
        assert!(told(&w, app).await.is_empty());
        w.deliver(&w.alice, "wallet", &w.bob, &[app.app_id()], &second);
        // The note and the mark say it: no file is read.
        read(app).await;
        assert_eq!(told(&w, app).await, [paid.0]);
        assert!(kept(app, "pr/").await.is_empty());
        assert_eq!(shown(app, &paid.0).await, Some((true, true)));
    }
    assert!(!mover.holds(&paid.0));
}

/// The proof of a second payment for January waits while the payment method can't name its
/// settlement. The record of its request notes January, whose own moved, so the till looks no file
/// up for it (Paykit spec 6.1, "A late message or payment"), and tells bob once the method answers.
/// It asks for the file, which it doesn't get, only the once that its list does.
#[tokio::test]
async fn test_history_proof_of_a_noted_period_is_never_looked_up() {
    let (w, mut shop, mut wallet) = day_0().await;
    let (request, sale) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
    let mover = Mover::join(&w, &w.bob, "mover", Side::Payee(None), &shop);
    let first = proof_of(&w, &mut shop, &request, &sale, january()).await;
    let second = second_proof(&w, &shop, &request).await;
    w.deliver(&w.alice, "wallet", &w.bob, &[shop.app_id()], &first);
    read(&mut shop).await;
    let paid = record(&mover, &request, january());
    credits(&mut shop, &paid.0).await;
    w.clock.set_ms(february().ends_at + MOVES_AFTER_MS);
    moves(&mover, &request, january());
    renew_shop(&w);
    let mut till = w.join(&w.bob, "till", selling()).await;
    w.rail.settlement_not_now(true);
    w.deliver(&w.alice, "wallet", &w.bob, &[till.app_id()], &second);
    let homeserver = NoFolder::of(&w);
    homeserver.says(Folder::There);
    let side = Side::Payee(None);
    let file = mover.files_of(&mover.root().unwrap(), &paid.0)[0];
    homeserver.holds_back(side.path(Kind::Records, &file));
    idle_at(&*homeserver, &mut till).await;
    assert_eq!(kept(&till, "pr/").await.len(), 1);
    assert_eq!(homeserver.files_asked(&side), 1);
    assert!(told(&w, &till).await.is_empty());
    w.rail.settlement_not_now(false);
    read(&mut till).await;
    assert_eq!(told(&w, &till).await, [paid.0]);
    assert!(kept(&till, "pr/").await.is_empty());
}

/// Alice's proof for January comes again to a shop that never had its record, and can't read the
/// files. January was credited with that settlement, so there is nothing to credit. With another
/// one the shop can't tell, and leaves it to its user.
#[tokio::test]
async fn test_history_period_credited_by_its_mark_is_never_shown_as_open() {
    for again in [true, false] {
        let (w, mut shop, mut wallet) = day_0().await;
        let (request, sale) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
        let mover = Mover::join(&w, &w.bob, "mover", Side::Payee(None), &shop);
        let mut proof = proof_of(&w, &mut shop, &request, &sale, january()).await;
        w.deliver(&w.alice, "wallet", &w.bob, &[shop.app_id()], &proof);
        read(&mut shop).await;
        let moved = record(&mover, &request, january());
        credits(&mut shop, &moved.0).await;
        if !again {
            proof = second_proof(&w, &shop, &request).await;
        }
        w.clock.set_ms(moved.1 + MOVES_AFTER_MS);
        mover.run(&[moved]);
        renew_shop(&w);
        let mut till = w.join(&w.bob, "till", selling()).await;
        w.deliver(&w.alice, "wallet", &w.bob, &[till.app_id()], &proof);
        read(&mut till).await;
        let shown = shown(&till, &moved.0).await;
        assert_eq!(shown, (!again).then_some((true, false)));
    }
}

/// Bob confirms January after alice's record of it moved. Her wallet verifies the receipt by the
/// proof in the file and by the subscription's own record, which stays, and writes January's back
/// with it.
#[tokio::test]
async fn test_history_receipt_brings_its_moved_period_back() {
    let (w, mut shop, mut wallet) = day_0().await;
    let (request, sale) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
    w.clock.set_ms(january().starts_at + DAY_MS);
    let options = PayOptions::default();
    let paid = by_user(&*w.homeserver, &mut wallet, &request, january(), options).await;
    assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
    let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
    let paid = record(&mover, &request, january());
    w.clock.set_ms(paid.1 + MOVES_AFTER_MS);
    moves(&mover, &request, january());
    read(&mut shop).await;
    let sales = shop.payee_activity().await.unwrap();
    let sold = sales.iter().find(|one| one.record == sale).unwrap();
    let mut later = w.wallet("later").await;
    credits(&mut shop, &sold.periods[0].record).await;
    idle(&w, &mut later).await;
    let held = json(&mover.value(&paid.0).unwrap());
    assert!(!held["receipt"].is_null() && !held["proof"].is_null());
    assert_eq!(payments(&w), 1);
}
