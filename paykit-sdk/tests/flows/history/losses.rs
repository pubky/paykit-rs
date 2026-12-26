//! After a provider loss the new service holds what alice's apps upload, which may be a copy of
//! a record from before it moved, or a history record from before the last move. What the
//! Homeserver has still counts (Paykit spec 6.1, 7.3).

use std::collections::BTreeSet;
use std::sync::Arc;

use paykit_lib::bodies::PaymentReceipt;
use paykit_lib::records::{ActivityRecord, ActivitySide};
use paykit_sdk::{
    AppScopes, HistoryWork, PayOptions, PayeeStatus, Paykit, PaykitConfig, Rail, ReceiptDetails,
    Refusal, RequestRef, RequestedScopes,
};
use pubky_dispatch_client::app::UserConfirmed;
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::testing::{Fault, ScriptedDispatch};
use pubky_dispatch_core::http::ErrorCode;
use pubky_dispatch_core::message::MessagePlaintext;
use pubky_dispatch_core::records::{RemovedApp, DAY_MS};

use super::format::{Kind, Name, Side};
use super::mover::{json, Mover, MOVES_AFTER_MS};
use super::payee::{credits, credits_no_more, shown, Sale};
use super::periods::record;
use super::{
    by_hand, by_hand_over, day_0, doubt, idle, idle_at, payments, pays_by_itself, read, wallet_at,
    works, Folder, NoFolder, Sent, MONTH_MS, OLD_MS,
};
use crate::common::{store, World};
use crate::credit_once::selling;
use crate::divergent::confirm_refused;
use crate::period_payments::{details, february, january, monthly};
use crate::periods::period_proof;
use crate::provider_loss::{declare_loss, follow_loss};
use crate::stored::kept;

pub(super) fn paying() -> RequestedScopes {
    AppScopes::new().pay().build().unwrap()
}

/// Bob's `plaintext` comes to alice's `app` at `next`, the service she uses since the loss.
pub(super) async fn comes_after_the_loss(
    w: &World,
    next: &ScriptedDispatch,
    from: &str,
    app: &mut Paykit,
    plaintext: &MessagePlaintext,
) {
    let keys = w.bob.identity().app_keys(from);
    let cert = w.bob.dispatch().app(&keys.app_id_bytes()).cert.unwrap();
    next.send_plaintext(w.bob_id(), &cert, plaintext, &[app.app_id()])
        .unwrap();
    read(app).await;
}

/// `next` refuses for good what the next app to follow the loss still holds. That app goes on with
/// what another own app brought there (Dispatch spec 12.6).
fn refuse_the_next_upload(next: &ScriptedDispatch) {
    next.fail_next(Fault::Error {
        path: "/recovery/upload".into(),
        code: ErrorCode::Conflict,
        current: serde_json::Value::Null,
    });
}

/// `app` begins to follow the loss to `next`, which refuses what the app still holds: it hasn't
/// listed what `next` has.
pub(super) async fn follows_unlisted(next: &ScriptedDispatch, app: &mut Paykit) {
    refuse_the_next_upload(next);
    app.app_mut().refresh_identity().await.unwrap();
    app.receive(None).await.unwrap();
    let followed = app.app().recovery_info().await.unwrap().unwrap();
    let owed = app.app().listing_owed().await.unwrap();
    assert!(!followed.steps_done || owed, "{followed:?}");
}

/// `app` follows the loss to `next`, which refuses what the app still holds.
pub(super) async fn follows_with_its_upload_refused(next: &ScriptedDispatch, app: &mut Paykit) {
    refuse_the_next_upload(next);
    follow_loss(app).await;
}

/// Alice's app `name` joins at `next`.
pub(super) async fn joins(
    w: &World,
    next: &ScriptedDispatch,
    name: &str,
    scopes: RequestedScopes,
) -> Paykit {
    let approved = w.approve(&w.alice, name, &scopes);
    let doc = w.homeserver.identity_doc(&w.alice_id()).unwrap();
    next.deliver_identity(&doc).unwrap();
    let rail = Arc::clone(&w.rail) as Arc<dyn Rail>;
    let env = w.env(&w.alice, store());
    let config = PaykitConfig::default();
    let mut app = Paykit::join(env, config, approved, rail, w.timer())
        .await
        .unwrap();
    app.app_mut().invite(&w.bob_id()).await.unwrap();
    read(&mut app).await;
    app
}

/// Alice paid bob's request from her wallet, and its record moved. Her tablet was off since
/// before the payment.
struct Paid {
    w: World,
    wallet: Paykit,
    tablet: Paykit,
    mover: Mover,
    sent: Sent,
    /// The index before that move, if there was one.
    before: Option<Name>,
}

/// `known`: an earlier record moved before the tablet went off, so it has a history record.
async fn paid(known: bool) -> Paid {
    let (w, _shop, mut wallet) = day_0().await;
    let mut tablet = w.wallet("tablet").await;
    let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
    if known {
        let earlier = Sent::new(&w, "earlier", None);
        earlier.comes_to(&w, &mut wallet).await;
        by_hand(&w, &mut wallet, &earlier.request).await.unwrap();
        w.clock.advance_ms(MONTH_MS);
        mover.run(&[earlier.payer_record(&mover)]);
    }
    let sent = Sent::new(&w, "paid", None);
    sent.comes_to(&w, &mut wallet).await;
    read(&mut tablet).await;
    by_hand(&w, &mut wallet, &sent.request).await.unwrap();
    w.clock.advance_ms(MONTH_MS);
    let before = mover.root();
    mover.run(&[sent.payer_record(&mover)]);
    read(&mut wallet).await;
    Paid {
        w,
        wallet,
        tablet,
        mover,
        sent,
        before,
    }
}

/// `app` pays `sent` neither by itself nor by hand, before and after it had time to read the
/// Homeserver, and says that it is paid then.
async fn pays_nothing(w: &World, app: &mut Paykit, sent: &Sent) {
    let before = payments(w);
    assert!(!pays_by_itself(app, &sent.request).await);
    assert!(by_hand(w, app, &sent.request).await.is_err());
    idle(w, app).await;
    assert!(!pays_by_itself(app, &sent.request).await);
    let again = by_hand(w, app, &sent.request).await;
    assert_eq!(again, Err(Refusal::AlreadyPaid));
    assert_eq!(payments(w), before);
}

/// The tablet uploads its unpaid copy of the request, and the wallet that paid is gone. With an
/// older history record or with none, the index says what the copy doesn't.
#[tokio::test]
async fn test_history_loss_unpaid_copy_of_a_moved_request_isnt_paid() {
    for known in [false, true] {
        let Paid {
            w,
            wallet,
            mut tablet,
            sent,
            ..
        } = paid(known).await;
        drop(wallet);
        let next = declare_loss(&w);
        follow_loss(&mut tablet).await;
        let keys = tablet
            .app()
            .record_key(&Side::Payer.record(&sent.natural_key()));
        assert!(next.record(&keys.unwrap()).is_some(), "{known}");
        pays_nothing(&w, &mut tablet, &sent).await;
    }
}

/// A wallet that joins after the loss has neither the request nor any history record: the
/// folder alone says that something moved, and that this was paid.
#[tokio::test]
async fn test_history_loss_with_no_app_left_forgets_no_payment() {
    let Paid {
        w,
        wallet,
        tablet,
        sent,
        ..
    } = paid(false).await;
    drop((wallet, tablet));
    let next = declare_loss(&w);
    let mut later = joins(&w, &next, "later", paying()).await;
    comes_after_the_loss(&w, &next, "shop", &mut later, &sent.plaintext).await;
    pays_nothing(&w, &mut later, &sent).await;
}

/// What the user's Homeserver has after it was set back as well.
#[derive(Clone, Copy, Debug)]
enum SetBack {
    /// Nothing.
    Nothing,
    /// An index from before the last move.
    Older,
    /// The files of the last move, with no root that leads to them.
    NoRoot,
}

/// The Homeserver was set back as well, and nothing there says any more that the request moved.
/// That doesn't make it unpaid: the loss's doubt stays, for the tablet's older copy, and for a
/// wallet that joins after the loss and gets the request again.
#[tokio::test]
async fn test_history_loss_folder_set_back_leaves_a_paid_request_in_doubt() {
    for set_back in [SetBack::Nothing, SetBack::Older, SetBack::NoRoot] {
        for has_copy in [true, false] {
            let Paid {
                w,
                wallet,
                tablet,
                mover,
                sent,
                before,
            } = paid(matches!(set_back, SetBack::Older)).await;
            drop(wallet);
            match set_back {
                SetBack::Nothing | SetBack::Older => mover.set_back(before),
                SetBack::NoRoot => mover.lose(Kind::Root, &mover.root().unwrap()),
            }
            let paid_before = payments(&w);
            let next = declare_loss(&w);
            let mut app = tablet;
            if has_copy {
                follow_loss(&mut app).await;
            } else {
                app = joins(&w, &next, "later", paying()).await;
                comes_after_the_loss(&w, &next, "shop", &mut app, &sent.plaintext).await;
            }
            // Before it read the folder, and after.
            for _ in 0..2 {
                assert!(!pays_by_itself(&mut app, &sent.request).await);
                let seen = doubt(by_hand(&w, &mut app, &sent.request).await);
                assert!(seen.before_loss.is_some(), "{set_back:?} {has_copy}");
                idle(&w, &mut app).await;
            }
            assert_eq!(payments(&w), paid_before);
        }
    }
}

/// The same for alice's shop. Bob's payment was credited, and its record moved. The tablet has the
/// request as unpaid, and gets the proof again: it credits it only where its user says so.
#[tokio::test]
async fn test_history_loss_folder_set_back_credits_no_proof_by_itself() {
    let w = World::new();
    let mut shop = w.join(&w.alice, "shop", selling()).await;
    let mut tablet = w.join(&w.alice, "tablet", selling()).await;
    let _wallet = w.join(&w.bob, "wallet", paying()).await;
    let mover = Mover::join(&w, &w.alice, "mover", Side::Payee(None), &shop);
    let sale = Sale::new(&w, &mut shop).await;
    read(&mut tablet).await;
    let record = sale.record(&mover);
    let proof = sale.paid(&w, &shop, 1).await;
    w.deliver(&w.bob, "wallet", &w.alice, &[shop.app_id()], &proof);
    read(&mut shop).await;
    credits(&mut shop, &record.0).await;
    w.clock.advance_ms(MONTH_MS);
    mover.run(&[record]);
    drop(shop);
    mover.set_back(None);
    let next = declare_loss(&w);
    follow_loss(&mut tablet).await;
    comes_after_the_loss(&w, &next, "wallet", &mut tablet, &proof).await;
    for _ in 0..2 {
        let credited = tablet.confirm_payment(&record.0).await;
        let refused = credited.unwrap_err().refusal().cloned();
        assert_eq!(refused, Some(Refusal::MaybeCredited));
        assert_eq!(shown(&tablet).await[&record.0], PayeeStatus::ProofReceived);
        idle(&w, &mut tablet).await;
    }
}

/// The history record that comes back names an index from before the request moved: every root
/// in the folder counts.
#[tokio::test]
async fn test_history_loss_older_history_record_hides_no_later_file() {
    let (w, _shop, mut wallet) = day_0().await;
    let mut tablet = w.wallet("tablet").await;
    let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
    let mut sent = Vec::new();
    for reference in ["one", "two"] {
        let one = Sent::new(&w, reference, None);
        one.comes_to(&w, &mut wallet).await;
        by_hand(&w, &mut wallet, &one.request).await.unwrap();
        w.clock.advance_ms(MONTH_MS);
        mover.run(&[one.payer_record(&mover)]);
        // The tablet reads of the first move alone.
        if sent.is_empty() {
            read(&mut tablet).await;
        }
        sent.push(one);
    }
    drop(wallet);
    let next = declare_loss(&w);
    follow_loss(&mut tablet).await;
    for one in &sent {
        comes_after_the_loss(&w, &next, "shop", &mut tablet, &one.plaintext).await;
        pays_nothing(&w, &mut tablet, one).await;
    }
}

/// Nothing names a history since the loss. A request of today is paid by itself all the same. One
/// that comes when it is old isn't, though it is dated after the loss's window, and by hand it is
/// paid only over the doubt until the wallet asked for the folder. An empty folder ends the doubt,
/// and one it isn't approved for does too: only a request from before the window's end may be in
/// it, and stays in doubt.
#[tokio::test]
async fn test_history_loss_old_request_waits_for_the_folder_and_a_new_one_doesnt() {
    for folder in [Folder::There, Folder::NotApproved] {
        let (w, _shop, _) = day_0().await;
        let own = NoFolder::of(&w);
        let mut wallet = wallet_at(&w, "tablet", Arc::clone(&own)).await;
        let next = declare_loss(&w);
        let window_ends_ms = follow_loss(&mut wallet).await;
        w.clock.set_ms(window_ends_ms - DAY_MS);
        let before = Sent::new(&w, "before", None);
        w.clock.set_ms(window_ends_ms + DAY_MS);
        let old = Sent::new(&w, "old", None);
        w.clock.advance_ms(OLD_MS);
        let new = Sent::new(&w, "new", None);
        for sent in [&before, &old, &new] {
            comes_after_the_loss(&w, &next, "shop", &mut wallet, &sent.plaintext).await;
        }
        assert!(!pays_by_itself(&mut wallet, &old.request).await);
        assert!(pays_by_itself(&mut wallet, &new.request).await);
        for says in [Folder::Away, folder] {
            own.says(says);
            // A payment by hand doesn't list the folder itself.
            let options = PayOptions::default();
            doubt(by_hand_over(&*own, &mut wallet, &old.request, options).await);
        }
        assert_eq!(payments(&w), 1);
        idle_at(&*own, &mut wallet).await;
        let options = PayOptions::default();
        let paid = by_hand_over(&*own, &mut wallet, &old.request, options).await;
        paid.unwrap();
        assert_eq!(payments(&w), 2);
        let options = PayOptions::default();
        let paid = by_hand_over(&*own, &mut wallet, &before.request, options).await;
        let may_be_moved = folder == Folder::NotApproved;
        assert_eq!(doubt(paid).may_be_moved, may_be_moved);
        assert_eq!(payments(&w), 2);
    }
}

/// The payee's: alice's shop sends the details of a new Billing Period. Those of an old one that
/// has no record it sends too where the subscription is from after the loss, as its record would
/// note the period. For one from before the loss the note may be gone, and the shop asks for the
/// folder first: it is empty, or the shop isn't approved for it, and the period is dated after the
/// loss's window.
#[tokio::test]
async fn test_history_loss_old_period_waits_for_the_folder_and_a_new_one_doesnt() {
    for (folder, before) in [
        (Folder::There, true),
        (Folder::NotApproved, true),
        (Folder::NotApproved, false),
    ] {
        let w = World::new();
        let own = NoFolder::of(&w);
        own.says(folder);
        let (kept, config) = (store(), PaykitConfig::default());
        let joined = w.join_with(&w.alice, "shop", selling(), config, Arc::clone(&kept));
        let app_id = joined.await.app_id();
        let homeserver = Arc::clone(&own);
        let mut shop = w
            .load_with_homeserver(&w.alice, kept, app_id, homeserver)
            .await;
        let mut wallet = w.join(&w.bob, "wallet", paying()).await;
        if before {
            subscribes(&w, &mut shop, &mut wallet).await;
        }
        declare_loss(&w);
        let window_ends_ms = follow_loss(&mut shop).await;
        w.clock.set_ms(window_ends_ms + DAY_MS);
        if !before {
            subscribes(&w, &mut shop, &mut wallet).await;
        }
        let sale = shop.payee_activity().await.unwrap()[0].record;
        w.clock.set_ms(january().ends_at + OLD_MS);
        read(&mut shop).await;
        for (period, asked, goes) in [
            (february(), false, true),
            (january(), false, !before),
            (january(), true, true),
        ] {
            if asked {
                idle_at(&*own, &mut shop).await;
            }
            let sent = details(period, "lnbc1invoice", w.clock.now_ms() + DAY_MS);
            let sent = shop.send_period_details(&sale, sent).await;
            assert_eq!(sent.is_ok(), goes, "{before}: {sent:?}");
        }
    }
}

/// The note of a paid period may be gone with the provider, so the index decides then. It lists no
/// record of January, for which alice's shop never had one: bob's late proof opens the period as
/// usual (Paykit spec 6.1, "A late message or payment"). The mark may be gone too, so she credits it
/// having seen that it may already be credited, and once.
#[tokio::test]
async fn test_history_loss_late_proof_opens_a_period_that_never_had_a_record() {
    let w = World::new();
    let mut shop = w.join(&w.alice, "shop", selling()).await;
    let mut wallet = w.join(&w.bob, "wallet", paying()).await;
    let mover = Mover::join(&w, &w.alice, "mover", Side::Payee(None), &shop);
    let request = subscribes(&w, &mut shop, &mut wallet).await;
    let sale = Sale::new(&w, &mut shop).await;
    let paid = sale.paid(&w, &shop, 1).await;
    w.deliver(&w.bob, "wallet", &w.alice, &[shop.app_id()], &paid);
    read(&mut shop).await;
    let moved = sale.record(&mover);
    credits(&mut shop, &moved.0).await;
    w.clock.advance_ms(MONTH_MS);
    mover.run(&[moved]);
    let next = declare_loss(&w);
    follow_loss(&mut shop).await;
    w.clock.set_ms(january().ends_at + OLD_MS);
    idle(&w, &mut shop).await;
    let body = period_proof(&w, shop.app_id(), january()).await;
    let (kind, refs) = ("paykit.payment_proof", vec![request.request_hash]);
    let late = w.sign_as(&w.bob, "wallet", &w.alice, kind, refs, body);
    comes_after_the_loss(&w, &next, "wallet", &mut shop, &late).await;
    let opened = record(&mover, &request, january()).0;
    assert!(next.record(&opened).is_some());
    let refused = shop.confirm_payment(&opened).await.unwrap_err();
    assert_eq!(refused.refusal(), Some(&Refusal::MaybeCredited));
    let seen = ReceiptDetails::new().with_maybe_credited_confirmed(UserConfirmed::new());
    let receipt = shop.confirm_payment_with(&opened, seen).await.unwrap();
    credits_no_more(&mut shop, &opened, &receipt.unwrap()).await;
}

/// Bob's `wallet` accepts a subscription at alice's `shop`: its request.
async fn subscribes(w: &World, shop: &mut Paykit, wallet: &mut Paykit) -> RequestRef {
    shop.app_mut().invite(&w.bob_id()).await.unwrap();
    wallet.app_mut().invite(&w.alice_id()).await.unwrap();
    let plan = monthly().with_proposal_expires_at_ms(w.clock.now_ms() + DAY_MS);
    let sent = shop.send_request(w.bob_id(), plan).await.unwrap();
    read(wallet).await;
    let request = sent.request.unwrap();
    wallet.accept_subscription(&request).await.unwrap();
    read(shop).await;
    request
}

/// The user replaced the phone that moved the payments. After the loss nothing dates its history
/// record any more, and it still says where the files are.
#[tokio::test]
async fn test_history_loss_history_record_of_a_replaced_app_still_counts() {
    let Paid {
        w,
        mut wallet,
        tablet,
        mover,
        sent,
        ..
    } = paid(false).await;
    drop(tablet);
    w.clock.advance_ms(DAY_MS);
    let gone = RemovedApp {
        app_id: mover.app_id(),
        distrust_from: w.clock.now_ms(),
    };
    let removed = w.alice.next_doc(|body| {
        body.apps.retain(|app| app.app_id != gone.app_id);
        body.removed.push(gone);
    });
    removed.unwrap();
    read(&mut wallet).await;
    let next = declare_loss(&w);
    follow_loss(&mut wallet).await;
    let mut later = joins(&w, &next, "later", paying()).await;
    for app in [&mut wallet, &mut later] {
        comes_after_the_loss(&w, &next, "shop", app, &sent.plaintext).await;
        pays_nothing(&w, app, &sent).await;
    }
}

/// Alice sells: her shop credited bob's payment and its record moved. Her tablet was off since
/// before the credit, and nobody else is left. The tablet's copy is an unpaid request, and the
/// file says that it was credited: another proof of the same payment credits nothing, and the
/// user sees it as credited.
#[tokio::test]
async fn test_history_loss_older_copy_of_a_credited_request_is_credited_once() {
    let w = World::new();
    let mut shop = w.join(&w.alice, "shop", selling()).await;
    let mut tablet = w.join(&w.alice, "tablet", selling()).await;
    let _wallet = w.join(&w.bob, "wallet", paying()).await;
    let mover = Mover::join(&w, &w.alice, "mover", Side::Payee(None), &shop);
    let sale = Sale::new(&w, &mut shop).await;
    read(&mut tablet).await;
    let (record, over_ms) = sale.record(&mover);
    let proof = sale.paid(&w, &shop, 1).await;
    w.deliver(&w.bob, "wallet", &w.alice, &[shop.app_id()], &proof);
    read(&mut shop).await;
    let receipt = credits(&mut shop, &record).await;
    w.clock.advance_ms(MONTH_MS);
    mover.run(&[(record, over_ms)]);
    drop(shop);
    let next = declare_loss(&w);
    follow_loss(&mut tablet).await;
    assert!(next.record(&record).is_some());
    comes_after_the_loss(&w, &next, "wallet", &mut tablet, &proof).await;
    credits_no_more(&mut tablet, &record, &receipt).await;
    idle(&w, &mut tablet).await;
    credits_no_more(&mut tablet, &record, &receipt).await;
    assert_eq!(shown(&tablet).await[&record], PayeeStatus::Receipted);
}

/// Bob's request moved unpaid, and only then the provider was lost. His late proof brings the
/// record to the new service. What the lost one had last nobody knows, so alice's user credits it
/// only having seen that it may already be credited, and once.
#[tokio::test]
async fn test_history_loss_late_proof_of_an_unpaid_request_is_credited_only_by_hand() {
    let w = World::new();
    let mut shop = w.join(&w.alice, "shop", selling()).await;
    let _wallet = w.join(&w.bob, "wallet", paying()).await;
    let mover = Mover::join(&w, &w.alice, "mover", Side::Payee(None), &shop);
    let sale = Sale::new(&w, &mut shop).await;
    let (record, over_ms) = sale.record(&mover);
    let proof = sale.paid(&w, &shop, 1).await;
    w.clock.advance_ms(MONTH_MS);
    mover.run(&[(record, over_ms)]);
    drop(shop);
    let mut tablet = w.join(&w.alice, "tablet", selling()).await;
    idle(&w, &mut tablet).await;
    let next = declare_loss(&w);
    follow_loss(&mut tablet).await;
    idle(&w, &mut tablet).await;
    comes_after_the_loss(&w, &next, "wallet", &mut tablet, &proof).await;
    idle(&w, &mut tablet).await;
    assert!(next.record(&record).is_some());
    let plain = tablet.confirm_payment(&record).await;
    let refused = plain.as_ref().err().and_then(|error| error.refusal());
    assert_eq!(refused, Some(&Refusal::MaybeCredited), "{plain:?}");
    let by_alice = ReceiptDetails::new().with_maybe_credited_confirmed(UserConfirmed::new());
    let receipt = tablet.confirm_payment_with(&record, by_alice).await;
    let receipt = receipt.unwrap().unwrap();
    credits_no_more(&mut tablet, &record, &receipt).await;
}

/// The same before a credit, where the write that joins the file's receipt fails: the record at the
/// new service goes on lacking it, and what the tablet read of the file alone keeps the payment from
/// a second credit, also by hand.
#[tokio::test]
async fn test_history_loss_payment_credited_in_its_file_alone_is_credited_once() {
    let w = World::new();
    let mut shop = w.join(&w.alice, "shop", selling()).await;
    let mut tablet = w.join(&w.alice, "tablet", selling()).await;
    let _wallet = w.join(&w.bob, "wallet", paying()).await;
    let mover = Mover::join(&w, &w.alice, "mover", Side::Payee(None), &shop);
    let sale = Sale::new(&w, &mut shop).await;
    read(&mut tablet).await;
    let (record, over_ms) = sale.record(&mover);
    let proof = sale.paid(&w, &shop, 1).await;
    w.deliver(&w.bob, "wallet", &w.alice, &[shop.app_id()], &proof);
    read(&mut shop).await;
    let receipt = credits(&mut shop, &record).await;
    w.clock.advance_ms(MONTH_MS);
    mover.run(&[(record, over_ms)]);
    drop(shop);
    let next = declare_loss(&w);
    follow_loss(&mut tablet).await;
    // What the new service lacks of the index is written before, so only the join fails.
    idle(&w, &mut tablet).await;
    comes_after_the_loss(&w, &next, "wallet", &mut tablet, &proof).await;
    next.fail_next(Fault::Error {
        path: "/ops".into(),
        code: ErrorCode::TooLarge,
        current: serde_json::Value::Null,
    });
    // What the host has the app read before each credit.
    let work = HistoryWork::before_credit(&record);
    works(&*w.homeserver, &mut tablet, work).await;
    let held = tablet.app().shared_record(&record).await.unwrap().unwrap();
    let held = json(held.content.value().unwrap());
    assert!(!held["proof"].is_null() && held["receipt"].is_null());
    credits_no_more(&mut tablet, &record, &receipt).await;
    // The second time nothing is left of the scripted refusal, which could hide a credit.
    for _ in 0..2 {
        let by_alice = ReceiptDetails::new().with_maybe_credited_confirmed(UserConfirmed::new());
        let again = tablet.confirm_payment_with(&record, by_alice).await;
        assert!(!matches!(again, Ok(Some(_))), "{again:?}");
    }
}

/// Alice's tablet alone has bob's proof, and was off through the loss. Her shop's unpaid copy
/// expired and moved. The tablet brings the proof back over that, and it is credited once.
#[tokio::test]
async fn test_history_loss_proof_of_an_offline_app_survives_the_move() {
    let w = World::new();
    let mut shop = w.join(&w.alice, "shop", selling()).await;
    let mut tablet = w.join(&w.alice, "tablet", selling()).await;
    let _wallet = w.join(&w.bob, "wallet", paying()).await;
    let mut mover = Mover::join(&w, &w.alice, "mover", Side::Payee(None), &shop);
    let sale = Sale::new(&w, &mut shop).await;
    read(&mut tablet).await;
    let record = sale.record(&mover);
    let proof = sale.paid(&w, &shop, 1).await;
    w.deliver(&w.bob, "wallet", &w.alice, &[tablet.app_id()], &proof);
    read(&mut tablet).await;
    let next = declare_loss(&w);
    follow_loss(&mut shop).await;
    mover.goes_on_at(Arc::clone(&next), w.clock.now_ms());
    w.clock.advance_ms(2 * MOVES_AFTER_MS);
    mover.run(&[record]);
    follow_loss(&mut tablet).await;
    idle(&w, &mut tablet).await;
    let proved = shown(&tablet).await[&record.0].clone();
    assert_eq!(proved, PayeeStatus::ProofReceived);
    // The payment is from before the loss, which may have taken its mark: only her user credits
    // it, having seen that it may be credited already (Paykit spec 8.1 step 4).
    let refused = tablet.confirm_payment(&record.0).await.unwrap_err();
    assert_eq!(refused.refusal(), Some(&Refusal::MaybeCredited));
    let mut receipts = BTreeSet::new();
    // What the tablet wrote at the old service isn't what the new one has: she confirms that too.
    let seen = ReceiptDetails::new().with_maybe_credited_confirmed(UserConfirmed::new());
    let refused = tablet.confirm_payment_with(&record.0, seen).await;
    confirm_refused(&mut tablet, &refused.unwrap_err()).await;
    for app in [&mut tablet, &mut shop] {
        read(app).await;
        idle(&w, app).await;
        let seen = ReceiptDetails::new().with_maybe_credited_confirmed(UserConfirmed::new());
        let receipt = app.confirm_payment_with(&record.0, seen).await;
        receipts.extend(receipt.ok().flatten());
    }
    assert_eq!(receipts.len(), 1);
}

/// The same with bob's proof come to an app of alice's that is on: her shop, or one that joined
/// since. The tablet's upload, which conflicts with the delete, comes while that app reads the file,
/// and a read of the record shows it: the app writes nothing over it before the user confirmed it,
/// and brings the request back then (Paykit spec 6, "Divergent records").
#[tokio::test]
async fn test_history_loss_late_proof_ends_no_conflict_unseen() {
    for joined_since in [false, true] {
        let w = World::new();
        let mut shop = w.join(&w.alice, "shop", selling()).await;
        let mut tablet = w.join(&w.alice, "tablet", selling()).await;
        let _wallet = w.join(&w.bob, "wallet", paying()).await;
        let mut mover = Mover::join(&w, &w.alice, "mover", Side::Payee(None), &shop);
        let sale = Sale::new(&w, &mut shop).await;
        read(&mut tablet).await;
        let record = sale.record(&mover);
        let proof = sale.paid(&w, &shop, 1).await;
        w.deliver(&w.bob, "wallet", &w.alice, &[tablet.app_id()], &proof);
        read(&mut tablet).await;
        let next = declare_loss(&w);
        follow_loss(&mut shop).await;
        mover.goes_on_at(Arc::clone(&next), w.clock.now_ms());
        w.clock.advance_ms(2 * MOVES_AFTER_MS);
        mover.run(&[record]);
        if joined_since {
            shop = joins(&w, &next, "till", selling()).await;
        }
        comes_after_the_loss(&w, &next, "wallet", &mut shop, &proof).await;
        follow_loss(&mut tablet).await;
        let version = mover.version(&record.0);
        works(&*w.homeserver, &mut shop, HistoryWork::idle()).await;
        // Nor does the conflict stop the app from reading on.
        read(&mut shop).await;
        assert_eq!(
            mover.version(&record.0),
            version,
            "joined since: {joined_since}"
        );
        assert_eq!(
            kept(&shop, "pr/").await.len(),
            1,
            "joined since: {joined_since}"
        );
        let shown = shop.divergent_records().await.unwrap();
        assert_eq!(shown.len(), 1, "joined since: {joined_since}");
        let confirmed = shop.confirm_divergent(&shown[0], UserConfirmed::new());
        confirmed.await.unwrap();
        idle(&w, &mut shop).await;
        assert!(mover.has_proof(&record.0), "joined since: {joined_since}");
        assert!(kept(&shop, "pr/").await.is_empty());
    }
}

/// Alice paid bob, and her tablet, which was off through the loss, has his receipt. The receipt comes
/// to an app of hers that is on once her payment moved: her wallet, or one that joined since. The
/// tablet's upload conflicts with the delete, which only a read of the record shows: the app writes
/// nothing over it before the user confirmed it, and brings the payment back then (Paykit spec 6,
/// "Divergent records").
#[tokio::test]
async fn test_history_loss_late_receipt_ends_no_conflict_unseen() {
    for joined_since in [false, true] {
        let (w, _shop, mut wallet) = day_0().await;
        let mut tablet = w.wallet("tablet").await;
        let mut mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
        let sent = Sent::new(&w, "paid", None);
        sent.comes_to(&w, &mut wallet).await;
        by_hand(&w, &mut wallet, &sent.request).await.unwrap();
        read(&mut tablet).await;
        let record = sent.payer_record(&mover);
        let paid = mover.value(&record.0).unwrap();
        let paid = ActivityRecord::read(&paid, &w.alice_id(), ActivitySide::Payer).unwrap();
        let receipt = PaymentReceipt {
            attempt_id: wallet.payments().await.unwrap()[0].attempt_id,
            billing_period: None,
            metadata: None,
            payment_reference: None,
        };
        let refs = vec![paid.proof.unwrap().hash(), sent.request.request_hash];
        let (kind, body) = ("paykit.payment_receipt", receipt.to_body(2).unwrap());
        let receipt = w.sign_as(&w.bob, "shop", &w.alice, kind, refs, body);
        w.deliver(&w.bob, "shop", &w.alice, &[tablet.app_id()], &receipt);
        read(&mut tablet).await;
        let next = declare_loss(&w);
        follow_loss(&mut wallet).await;
        mover.goes_on_at(Arc::clone(&next), w.clock.now_ms());
        w.clock.advance_ms(2 * MOVES_AFTER_MS);
        mover.run(&[record]);
        if joined_since {
            wallet = joins(&w, &next, "later", paying()).await;
        }
        comes_after_the_loss(&w, &next, "shop", &mut wallet, &receipt).await;
        follow_loss(&mut tablet).await;
        let version = mover.version(&record.0);
        works(&*w.homeserver, &mut wallet, HistoryWork::idle()).await;
        // Nor does the conflict stop the app from reading on.
        read(&mut wallet).await;
        let case = format!("joined since: {joined_since}");
        assert_eq!(mover.version(&record.0), version, "{case}");
        assert_eq!(kept(&wallet, "pr/").await.len(), 1, "{case}");
        let shown = wallet.divergent_records().await.unwrap();
        assert_eq!(shown.len(), 1, "{case}");
        let confirmed = wallet.confirm_divergent(&shown[0], UserConfirmed::new());
        confirmed.await.unwrap();
        idle(&w, &mut wallet).await;
        let held = json(&mover.value(&record.0).unwrap());
        assert!(!held["receipt"].is_null(), "{case}: {held}");
        assert!(kept(&wallet, "pr/").await.is_empty(), "{case}");
    }
}

/// The loss comes in the middle of a move: the file and the index are written, and the new
/// service holds the records again as they were. Whoever moves them then loses nothing, and
/// they are in two files with the same values.
#[tokio::test]
async fn test_history_loss_in_the_middle_of_a_move_pays_nothing_again() {
    let (w, _shop, mut wallet) = day_0().await;
    let mut mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
    let sent = Sent::new(&w, "paid", None);
    sent.comes_to(&w, &mut wallet).await;
    by_hand(&w, &mut wallet, &sent.request).await.unwrap();
    w.clock.advance_ms(MONTH_MS);
    let record = sent.payer_record(&mover);
    let begun = mover.begin(&[record]);
    let first = mover.write(&begun);
    read(&mut wallet).await;
    let next = declare_loss(&w);
    follow_loss(&mut wallet).await;
    mover.goes_on_at(Arc::clone(&next), w.clock.now_ms());
    w.clock.advance_ms(2 * MOVES_AFTER_MS);
    let mut again = mover.begin(&[record]);
    // It joins the root that nothing names.
    again.roots.push(first);
    let root = mover.write(&again);
    assert_eq!(mover.files_of(&root, &record.0).len(), 2);
    let history = mover.point(&again, &root).unwrap();
    mover.delete(&again, 0, history).unwrap();
    let mut later = joins(&w, &next, "later", paying()).await;
    for app in [&mut wallet, &mut later] {
        comes_after_the_loss(&w, &next, "shop", app, &sent.plaintext).await;
        pays_nothing(&w, app, &sent).await;
    }
}
