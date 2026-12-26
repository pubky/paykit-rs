//! A restored app shows the payments it knew at once, before it has reached the Dispatch, and says
//! that its lists aren't complete. What it shows then is for display alone: nothing is paid,
//! accepted, credited or ended by it.

use std::sync::Arc;

use paykit_lib::collections::Collection;
use paykit_lib::derive::natural_key;
use paykit_lib::records::{ActivityRecord, ActivitySide};
use paykit_sdk::{
    AllowanceStatus, NotNowReason, PayOptions, PayOutcome, PayeeStatus, Paykit, PaykitBackup,
    PaykitConfig, PaykitError, Rail, ReceiptsOf, ReceivedReceipt, Refusal, RequestRef,
    RequestStatus, UnrequestedPayment,
};
use pubky_dispatch_client::app::{
    AppError, Collection as DispatchCollection, LocalWrite, RecordTarget,
};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::error::StoreError;
use pubky_dispatch_client::store::StateStore;
use pubky_dispatch_client::testing::TestSigner;
use pubky_dispatch_core::records::DAY_MS;
use serde_json::Map;

use super::format::{Kind, Side};
use super::mover::{Mover, MOVES_AFTER_MS};
use super::payee::{comes_to, credits, Sale};
use super::shown::{all, difference, Shown};
use super::{day_0, idle, payments, read, MONTH_MS};
use crate::allowance_executor::first_grant;
use crate::common::{
    btc, draft, endpoint, list_version, request_from, store, FinishRestore, World,
};
use crate::credit_once::{paid_request, refused_as_credited_elsewhere, selling};
use crate::hold_confirmation::reload;
use crate::period_payments::{
    by_policy, february, january, monthly, period_natural, subscribed_to,
};
use crate::provider_loss::{declare_loss, follow_loss};

const ON: &str = "btc-lightning-bolt11";
const REUSABLE: &str = "btc-lightning-bolt12";

/// `signer`'s app put back from `backup` over `device`. It has asked the Dispatch nothing yet.
async fn put_back(
    w: &World,
    signer: &TestSigner,
    device: &Arc<dyn StateStore>,
    backup: &PaykitBackup,
) -> Paykit {
    let backup = PaykitBackup::from_bytes(&backup.to_bytes().unwrap()).unwrap();
    let env = w.env(signer, Arc::clone(device));
    let rail = Arc::clone(&w.rail) as Arc<dyn Rail>;
    let restore = Paykit::restore(env, PaykitConfig::default(), &backup, rail, w.timer());
    Box::pin(restore).await.unwrap()
}

/// The keys of the copies that `app` keeps for its lists.
async fn copies(app: &Paykit) -> usize {
    let rows = app.app().protocol_scan("paykit", b"cp/").await.unwrap();
    rows.len()
}

/// What a restored app shows of `before` until it has listed its records, as in `now`: each payment
/// and each subscription, the latter held as after any restore, and no request that nobody paid. It
/// can't tell whether there are moved ones, and counts one where there may be.
fn known(before: &mut Shown, now: &Shown) {
    let paid_or_subscribed =
        |status: &RequestStatus| matches!(status, RequestStatus::Paid | RequestStatus::Subscribed);
    before
        .requests
        .entries
        .retain(|one| paid_or_subscribed(&one.status));
    before
        .payee_activity
        .entries
        .retain(|one| one.status != PayeeStatus::Requested);
    before.requests.complete = false;
    before.payee_activity.complete = false;
    before.receipts.complete = false;
    for (list, may_be) in [
        (&mut before.requests.not_loaded, now.requests.not_loaded),
        (
            &mut before.payee_activity.not_loaded,
            now.payee_activity.not_loaded,
        ),
    ] {
        assert!((*list, may_be) == (0, 1) || (*list, may_be) == (0, 0));
        *list = may_be;
    }
}

/// `now`, with each subscription as before the restore holds it.
fn without_holds(mut now: Shown) -> Shown {
    for one in &mut now.requests.entries {
        if one.recurring {
            assert_eq!(one.status, RequestStatus::Held);
            assert!(one.held.take().is_some());
            one.status = RequestStatus::Subscribed;
        }
    }
    now
}

/// Write the record at `natural` again, changed by another own app.
fn change(by: &Mover, side: &Side, natural: &[u8], how: impl FnOnce(&mut ActivityRecord)) {
    let held = by.value(&by.key(natural)).unwrap();
    let of = match side {
        Side::Payer => ActivitySide::Payer,
        Side::Payee(_) => ActivitySide::Payee,
    };
    let mut value = ActivityRecord::read(&held, &by.own(), of).unwrap();
    how(&mut value);
    by.overwrite(&side.record(natural), &value.to_json().unwrap());
}

fn same(before: &Shown, now: &mut Shown, when: &str) {
    now.payments_as_before(before);
    let changed = difference(before, now);
    assert!(changed.is_none(), "{when}: {}", changed.unwrap());
}

/// Alice's wallet and phone paid two requests, a Billing Period and a payment without a request;
/// bob's shop credited all but one. Each of both sides' apps is lost, and restored on a device that
/// can't reach the Dispatch: its lists show every payment as before, in the same order, with
/// receipts and details, also the one another own app made. They say that they aren't complete until
/// the first read, which adds the open request and changes nothing else.
#[tokio::test]
async fn test_after_restore_lists_show_every_payment_before_the_first_read() {
    let w = World::new();
    let mut shop = w.shop().await;
    let mut wallet = w.wallet("wallet").await;
    let mut phone = w.wallet("phone").await;
    let subscribed = subscribed_to(&w, &mut shop, &mut wallet, monthly());
    let (monthly, _) = Box::pin(subscribed).await;
    let period = by_policy(&mut wallet, &monthly, january()).await;
    assert!(matches!(period, Ok(PayOutcome::Paid { .. })), "{period:?}");
    let own = Box::pin(paid_request(&w, &mut shop, &mut wallet, ON, [0x61; 32])).await;
    let phones = Box::pin(paid_request(&w, &mut shop, &mut phone, ON, [0x62; 32])).await;
    let apps = [wallet.app_id(), phone.app_id()];
    w.list_to_alice(&mut shop, &apps, list_version(1, 1)).await;
    read(&mut wallet).await;
    let gift = UnrequestedPayment::new(w.bob_id(), btc("0.0015"))
        .with_options(PayOptions::default().with_endpoint(endpoint(REUSABLE)));
    wallet.pay_without_request(gift).await.outcome.unwrap();
    read(&mut shop).await;
    for one in shop.payee_activity().await.unwrap().iter() {
        let january = one.periods.iter().map(|period| period.record);
        let paid = (one.status == PayeeStatus::ProofReceived).then_some(one.record);
        for record in january.chain(paid).filter(|record| *record != phones.1) {
            shop.confirm_payment(&record).await.unwrap().unwrap();
        }
    }
    let open = request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
    read(&mut wallet).await;
    read(&mut shop).await;

    let requests = [monthly, own.0, phones.0, open];
    for (signer, app) in [(&w.alice, &mut wallet), (&w.bob, &mut shop)] {
        let backup = app.backup().await.unwrap();
        let mut before = all(app, &requests).await;
        let entries = before.requests.len() + before.payee_activity.len();
        assert_eq!(entries, 4 + usize::from(signer.origin() == w.bob.origin()));

        w.router.remove(signer.origin());
        let mut restored = put_back(&w, signer, &store(), &backup).await;
        assert!(restored.receive(None).await.is_err());
        let mut now = without_holds(all(&restored, &[]).await);
        let after = all(app, &requests).await;
        before.details.clear();
        known(&mut before, &now);
        same(&before, &mut now, "before the first read");
        assert!(!now.requests.complete && !now.payee_activity.complete);
        assert!(!now.receipts.complete);
        assert!(!restored.allowances().await.unwrap().complete);

        w.router.add_dispatch(signer.origin(), signer.dispatch());
        read(&mut restored).await;
        restored.finish_restore().await.unwrap();
        let mut now = all(&restored, &requests).await;
        same(&after, &mut now, "once listed");
        assert!(now.requests.complete && now.payee_activity.complete);
        assert!(now.receipts.complete);
        assert!(restored.allowances().await.unwrap().complete);
    }
}

/// The wallet is restored in place from a backup made before its last payments, one of them its
/// phone's, and the shop from one made before it credited any: each goes on showing them, from what
/// the installation kept, and keeps the shop's credited ones with their receipts alone.
#[tokio::test]
async fn test_after_restore_in_place_keeps_what_an_older_backup_lacks() {
    let w = World::new();
    let (device, till) = (store(), store());
    let shop = w.join_with(
        &w.bob,
        "shop",
        selling(),
        PaykitConfig::default(),
        till.clone(),
    );
    let mut shop = shop.await;
    let mut wallet = w.wallet_on("wallet", Arc::clone(&device)).await;
    let mut phone = w.wallet("phone").await;
    let first = Box::pin(paid_request(&w, &mut shop, &mut wallet, ON, [0x61; 32])).await;
    let older = wallet.backup().await.unwrap();
    let uncredited = shop.backup().await.unwrap();
    assert_eq!(copies(&shop).await, 1);
    let own = Box::pin(paid_request(&w, &mut shop, &mut wallet, ON, [0x62; 32])).await;
    let phones = Box::pin(paid_request(&w, &mut shop, &mut phone, ON, [0x63; 32])).await;
    for (_, record) in [&first, &own, &phones] {
        shop.confirm_payment(record).await.unwrap().unwrap();
    }
    read(&mut wallet).await;
    read(&mut shop).await;
    let sides = [
        (&w.alice, wallet, device, older, 3),
        (&w.bob, shop, till, uncredited, 0),
    ];
    for (signer, app, device, older, kept) in sides {
        let mut before = all(&app, &[]).await;
        assert_eq!(before.requests.len() + before.payee_activity.len(), 3);
        drop(app);
        let mut restored = put_back(&w, signer, &device, &older).await;
        assert_eq!(copies(&restored).await, kept);
        let mut now = all(&restored, &[]).await;
        known(&mut before, &now);
        same(&before, &mut now, "before the first read");
        read(&mut restored).await;
        restored.finish_restore().await.unwrap();
        let now = all(&restored, &[]).await;
        assert_eq!(now.requests.entries, before.requests.entries);
        assert_eq!(now.payee_activity.entries, before.payee_activity.entries);
        assert_eq!(now.receipts.entries, before.receipts.entries);
    }
}

/// What only a copy shows decides nothing. A restored app that can't reach the Dispatch neither
/// pays, accepts, declines nor cancels, by hand or by itself, credits nothing, and answers for no
/// single request or Allowance. Once it can, it pays and credits nothing a second time.
#[tokio::test]
async fn test_after_restore_incomplete_lists_let_no_payment_or_credit_through() {
    let (w, mut wallet, mut shop, grant) = Box::pin(first_grant()).await;
    let subscribed = subscribed_to(&w, &mut shop, &mut wallet, monthly());
    let (monthly, _) = Box::pin(subscribed).await;
    let mut phone = w.wallet("phone").await;
    let paid = Box::pin(paid_request(&w, &mut shop, &mut phone, ON, [0x61; 32])).await;
    let january = january();
    let by_phone = Box::pin(phone.pay_period(&monthly, &january, PayOptions::default())).await;
    assert!(matches!(by_phone.outcome, Ok(PayOutcome::Paid { .. })));
    shop.confirm_payment(&paid.1).await.unwrap().unwrap();
    let open = request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
    read(&mut wallet).await;
    read(&mut shop).await;
    let calls = w.rail.all_pay_calls();
    let backups = [wallet.backup().await.unwrap(), shop.backup().await.unwrap()];
    drop((wallet, shop));

    for signer in [&w.alice, &w.bob] {
        w.router.remove(signer.origin());
    }
    let mut wallet = put_back(&w, &w.alice, &store(), &backups[0]).await;
    let mut shop = put_back(&w, &w.bob, &store(), &backups[1]).await;
    let shown = wallet.requests().await.unwrap();
    let status = |request: &RequestRef| {
        let mut entries = shown.iter();
        entries
            .find(|one| one.request == *request)
            .map(|one| one.status.clone())
    };
    assert_eq!(status(&paid.0), Some(RequestStatus::Paid));
    assert_eq!(status(&monthly), Some(RequestStatus::Held));
    assert_eq!(status(&open), None);
    assert!(!shown.complete);
    let not_listed = Some(&Refusal::NotNow(NotNowReason::RecordsNotListed));
    for request in [&paid.0, &monthly, &open] {
        let refused = wallet.request(request).await.unwrap_err();
        assert_eq!(refused.refusal(), not_listed);
        let by_hand = wallet.pay_request(request, PayOptions::default()).await;
        assert!(by_hand.outcome.is_err());
        let automatic = Box::pin(wallet.pay_under_allowance(request, &grant)).await;
        assert!(automatic.outcome.is_err());
        assert!(wallet.accept_subscription(request).await.is_err());
        assert!(wallet.reject_request(request, None).await.is_err());
        assert!(wallet.cancel_request(request, None).await.is_err());
    }
    let by_hand = Box::pin(wallet.pay_period(&monthly, &january, PayOptions::default()));
    assert!(by_hand.await.outcome.is_err());
    assert!(by_policy(&mut wallet, &monthly, january).await.is_err());
    let allowances = wallet.allowances().await.unwrap();
    assert!(allowances.is_empty() && !allowances.complete);
    let refused = wallet.allowance(&grant).await.unwrap_err();
    assert_eq!(refused.refusal(), not_listed);
    assert!(wallet.accept_allowance(&grant).await.is_err());
    assert!(wallet.end_allowance(&grant).await.is_err());
    let activity = shop.payee_activity().await.unwrap();
    assert!(!activity.is_empty() && !activity.complete);
    for one in activity.iter() {
        assert!(!matches!(
            shop.confirm_payment(&one.record).await,
            Ok(Some(_))
        ));
        assert!(shop.cancel_sent_request(&one.record, None).await.is_err());
    }
    assert_eq!(w.rail.all_pay_calls(), calls);

    for signer in [&w.alice, &w.bob] {
        w.router.add_dispatch(signer.origin(), signer.dispatch());
    }
    for app in [&mut wallet, &mut shop] {
        read(app).await;
        app.finish_restore().await.unwrap();
    }
    let again = wallet.pay_request(&paid.0, PayOptions::default()).await;
    let again = again.outcome.unwrap_err();
    assert_eq!(again.refusal(), Some(&Refusal::AlreadyPaid));
    let again = by_policy(&mut wallet, &monthly, january).await;
    assert_eq!(again.unwrap_err().refusal(), Some(&Refusal::AlreadyPaid));
    assert_eq!(w.rail.all_pay_calls(), calls);
    let second = Box::pin(paid_request(&w, &mut shop, &mut phone, ON, [0x61; 32])).await;
    refused_as_credited_elsewhere(&mut shop, &second.1).await;
}

/// A copy goes once the record's history file is on the device, also one that a restored backup
/// brought of a record that had moved. The lists show the payment from the file then. The request
/// of a subscription never moves, and its copy stays.
#[tokio::test]
async fn test_after_restore_copies_go_once_their_records_moved() {
    let w = World::new();
    let mut shop = w.shop().await;
    let mut till = w.join(&w.bob, "till", selling()).await;
    let mut wallet = w.wallet("wallet").await;
    let (monthly, _) = Box::pin(subscribed_to(&w, &mut shop, &mut wallet, monthly())).await;
    let period = by_policy(&mut wallet, &monthly, january()).await;
    assert!(matches!(period, Ok(PayOutcome::Paid { .. })), "{period:?}");
    let over_ms = w.clock.now_ms() + DAY_MS;
    let (once, record) = Box::pin(paid_request(&w, &mut shop, &mut wallet, ON, [0x61; 32])).await;
    read(&mut till).await;
    // The period's record, the request's, and the subscription's.
    assert_eq!((copies(&wallet).await, copies(&till).await), (3, 3));
    shop.confirm_payment(&record).await.unwrap().unwrap();
    for app in [&mut wallet, &mut till] {
        read(app).await;
    }
    // The payee's app keeps the receipt with its record instead.
    assert_eq!((copies(&wallet).await, copies(&till).await), (3, 2));
    let backup = wallet.backup().await.unwrap();

    w.clock.set_ms(january().ends_at + MOVES_AFTER_MS);
    read(&mut wallet).await;
    let requests = [once, monthly];
    let before = all(&wallet, &requests).await;
    let payer = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
    let of =
        |request: &RequestRef| natural_key::request_record(&request.payee, &request.request_hash);
    payer.note(&of(&monthly), &[january()]);
    let of_january = payer.key(&period_natural(&monthly, january()));
    payer.run(&[
        (payer.key(&of(&once)), over_ms),
        (of_january, january().ends_at),
    ]);
    read(&mut wallet).await;
    assert_eq!(copies(&wallet).await, 3, "no file is on the device yet");
    idle(&w, &mut wallet).await;
    assert_eq!(copies(&wallet).await, 1);
    same(&before, &mut all(&wallet, &requests).await, "moved");

    let mut restored = put_back(&w, &w.alice, &store(), &backup).await;
    assert_eq!(copies(&restored).await, 3);
    let entries = restored.requests().await.unwrap().len();
    assert_eq!(entries, before.requests.len());
    read(&mut restored).await;
    restored.finish_restore().await.unwrap();
    assert_eq!(restored.requests().await.unwrap().len(), entries);
    idle(&w, &mut restored).await;
    assert_eq!(copies(&restored).await, 1);
    // The restore holds the subscription until its user confirms it, and its journal is past the
    // window of the payments made.
    let mut now = without_holds(all(&restored, &requests).await);
    now.details.clone_from(&before.details);
    now.payments.clone_from(&before.payments);
    same(&before, &mut now, "restored");
    assert_eq!(payments(&w), 2);
}

/// The payer's record of `request` that `app` holds, as `by` reads it.
async fn held_record(app: &Paykit, by: &Mover, request: &RequestRef) -> ActivityRecord {
    let natural = natural_key::request_record(&request.payee, &request.request_hash);
    let held = app.app().shared_record(&by.key(&natural)).await.unwrap();
    let value = held.unwrap().content.value().unwrap().to_vec();
    ActivityRecord::read(&value, &by.own(), ActivitySide::Payer).unwrap()
}

/// `app` shows the payment of `request` once, with `receipt`, in each list and by itself, and
/// counts `not_loaded` more as moved. It paid nothing for that.
async fn shows_receipt(
    w: &World,
    app: &Paykit,
    request: &RequestRef,
    receipt: &ReceivedReceipt,
    not_loaded: usize,
    when: &str,
) {
    for of in [ReceiptsOf::All, ReceiptsOf::Request(*request)] {
        let receipts = app.receipts(of).await.unwrap();
        assert_eq!(receipts.entries, std::slice::from_ref(receipt), "{when}");
        let counts = (receipts.left_out, receipts.not_loaded);
        assert_eq!(
            (counts, receipts.complete),
            ((0, not_loaded), true),
            "{when}"
        );
    }
    let requests = app.requests().await.unwrap();
    let counts = (requests.left_out, requests.not_loaded);
    assert_eq!(
        (counts, requests.complete),
        ((0, not_loaded), true),
        "{when}"
    );
    let [listed] = &requests.entries[..] else {
        panic!("{when}: {:?}", requests.entries);
    };
    assert_eq!(listed.status, RequestStatus::Paid, "{when}");
    assert_eq!(listed.receipt.as_ref(), Some(receipt), "{when}");
    let alone = app.request(request).await.unwrap();
    assert_eq!(alone.status, RequestStatus::Paid, "{when}");
    assert_eq!(alone.receipt.as_ref(), Some(receipt), "{when}");
    assert_eq!(payments(w), 1, "{when}");
}

/// The payer's receipt is in the copy that a backup brought, and neither in the record at the
/// Dispatch nor in its only file: the lists show it from the copy, which stays, as the only one
/// that has it.
#[tokio::test]
async fn test_after_restore_copy_with_a_receipt_that_no_file_has_stays() {
    let w = World::new();
    let mut shop = w.shop().await;
    let mut wallet = w.wallet("wallet").await;
    let over_ms = w.clock.now_ms() + DAY_MS;
    let (once, record) = Box::pin(paid_request(&w, &mut shop, &mut wallet, ON, [0x61; 32])).await;
    shop.confirm_payment(&record).await.unwrap().unwrap();
    read(&mut wallet).await;
    let kept = wallet.app().protocol_scan("paykit", b"cp/").await.unwrap();
    let kept: Vec<_> = kept
        .into_iter()
        .map(|(key, value)| LocalWrite::Put { key, value })
        .collect();
    let before = wallet.receipts(ReceiptsOf::All).await.unwrap().entries;
    assert_eq!((kept.len(), before.len()), (1, 1));

    let payer = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
    let natural = natural_key::request_record(&once.payee, &once.request_hash);
    let record = payer.key(&natural);
    change(&payer, &Side::Payer, &natural, |value| value.receipt = None);
    let device = store();
    let mut later = w.wallet_on("later", Arc::clone(&device)).await;
    let app = later.app_mut();
    app.protocol_commit("paykit", &kept).await.unwrap();
    payer.write_again(&record);
    read(&mut later).await;
    let held = held_record(&later, &payer, &once).await;
    assert!(held.proof.is_some() && held.receipt.is_none());
    shows_receipt(&w, &later, &once, &before[0], 0, "read").await;
    let mut later = reload(&w, later, device).await;
    shows_receipt(&w, &later, &once, &before[0], 0, "loaded again").await;
    w.clock.advance_ms(MONTH_MS);
    payer.run(&[(record, over_ms)]);
    read(&mut later).await;
    idle(&w, &mut later).await;
    let app = later.app();
    let filed = app.filed_record("paykit.payer_activity", &record);
    assert_eq!(filed.await.unwrap().len(), 1);
    let now = app.protocol_scan("paykit", b"cp/").await.unwrap();
    let now = now
        .into_iter()
        .map(|(key, value)| LocalWrite::Put { key, value });
    assert!(now.eq(kept), "the signed messages as they were");
    shows_receipt(&w, &later, &once, &before[0], 0, "moved").await;
}

/// The wallet is lost after its provider was, and its user's other wallet brings the record that
/// it holds to the new service: one from before the receipt. The wallet restored from its backup
/// shows the receipt from its copy at once, and once the record moved.
#[tokio::test]
async fn test_after_restore_older_record_after_a_loss_hides_no_receipt() {
    let w = World::new();
    let mut shop = w.shop().await;
    let mut wallet = w.wallet("wallet").await;
    let mut tablet = w.wallet("tablet").await;
    let over_ms = w.clock.now_ms() + DAY_MS;
    let (once, record) = Box::pin(paid_request(&w, &mut shop, &mut wallet, ON, [0x61; 32])).await;
    read(&mut tablet).await;
    shop.confirm_payment(&record).await.unwrap().unwrap();
    read(&mut wallet).await;
    let mut payer = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
    let kept = wallet.app().protocol_scan("paykit", b"cp/").await.unwrap();
    let before = wallet.receipts(ReceiptsOf::All).await.unwrap().entries;
    let backup = wallet.backup().await.unwrap();
    drop(wallet);

    let next = declare_loss(&w);
    follow_loss(&mut tablet).await;
    let device = store();
    let mut restored = put_back(&w, &w.alice, &device, &backup).await;
    follow_loss(&mut restored).await;
    let held = held_record(&restored, &payer, &once).await;
    assert!(held.proof.is_some() && held.receipt.is_none());
    // It has read no index at the new service yet, which may list a move.
    shows_receipt(&w, &restored, &once, &before[0], 1, "read").await;
    let mut restored = reload(&w, restored, device).await;
    shows_receipt(&w, &restored, &once, &before[0], 1, "loaded again").await;
    let journal = restored.payments().await.unwrap();
    assert_eq!(journal.len(), 1);
    assert_eq!(journal[0].receipt.as_ref(), Some(&before[0]));

    payer.goes_on_at(next, w.clock.now_ms());
    w.clock.advance_ms(2 * MOVES_AFTER_MS);
    let natural = natural_key::request_record(&once.payee, &once.request_hash);
    payer.run(&[(payer.key(&natural), over_ms)]);
    read(&mut restored).await;
    idle(&w, &mut restored).await;
    shows_receipt(&w, &restored, &once, &before[0], 0, "moved").await;
    let now = restored.app().protocol_scan("paykit", b"cp/");
    assert!(
        now.await.unwrap() == kept,
        "the signed messages as they were"
    );
}

/// A backup made on the user's new phone, which has the receipt, is restored over the older
/// installation it once came from: that one's copies take over what is new in the backup's.
#[tokio::test]
async fn test_after_restore_over_an_older_installation_shows_the_newer_backup() {
    let w = World::new();
    let mut shop = w.shop().await;
    let device = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&device)).await;
    let (_, record) = Box::pin(paid_request(&w, &mut shop, &mut wallet, ON, [0x61; 32])).await;
    let older = wallet.backup().await.unwrap();
    drop(wallet);
    let mut phone = put_back(&w, &w.alice, &store(), &older).await;
    read(&mut phone).await;
    phone.finish_restore().await.unwrap();
    shop.confirm_payment(&record).await.unwrap().unwrap();
    read(&mut phone).await;
    let before = phone.receipts(ReceiptsOf::All).await.unwrap().entries;
    assert_eq!(before.len(), 1);
    let newer = phone.backup().await.unwrap();
    drop(phone);
    let restored = put_back(&w, &w.alice, &device, &newer).await;
    let now = restored.receipts(ReceiptsOf::All).await.unwrap();
    assert!(!now.complete);
    assert_eq!(now.entries, before);
}

/// A subscription's paid Billing Period moved after its wallet was put back on the user's new phone.
/// That phone's backup, restored over the older installation, brings the note of the period: the
/// subscription is shown with it, though the older installation has a copy without one.
#[tokio::test]
async fn test_after_restore_over_an_older_installation_keeps_the_periods_noted_since() {
    let w = World::new();
    let mut shop = w.shop().await;
    let device = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&device)).await;
    let subscribed = subscribed_to(&w, &mut shop, &mut wallet, monthly());
    let (monthly, _) = Box::pin(subscribed).await;
    let older = wallet.backup().await.unwrap();
    assert_eq!(copies(&wallet).await, 1);
    drop(wallet);
    let mut other = w.wallet("other").await;
    let period = by_policy(&mut other, &monthly, january()).await;
    assert!(matches!(period, Ok(PayOutcome::Paid { .. })), "{period:?}");

    w.clock.set_ms(january().ends_at + MOVES_AFTER_MS);
    let mut phone = put_back(&w, &w.alice, &store(), &older).await;
    let payer = Mover::join(&w, &w.alice, "mover", Side::Payer, &other);
    let request = natural_key::request_record(&monthly.payee, &monthly.request_hash);
    payer.note(&request, &[january()]);
    let of_january = payer.key(&period_natural(&monthly, january()));
    payer.run(&[(of_january, january().ends_at)]);
    read(&mut phone).await;
    phone.finish_restore().await.unwrap();
    assert_eq!(copies(&phone).await, 1, "the period's record is gone");
    let newer = phone.backup().await.unwrap();
    drop(phone);

    let restored = put_back(&w, &w.alice, &device, &newer).await;
    let shown = restored.requests().await.unwrap();
    assert!(!shown.complete);
    let [subscription] = &shown.entries[..] else {
        panic!("{:?}", shown.entries);
    };
    let paid: Vec<_> = subscription
        .periods
        .iter()
        .map(|period| (period.billing_period, period.paid))
        .collect();
    assert_eq!(paid, [(january(), true)]);
}

/// The payer's acceptance reaches the shop after its credit. A shop restored from a backup made then
/// shows when the request was accepted.
#[tokio::test]
async fn test_after_restore_shows_an_acceptance_that_came_after_the_credit() {
    let (w, mut shop, _wallet) = day_0().await;
    let mover = Mover::join(&w, &w.bob, "mover", Side::Payee(None), &shop);
    let sent = Sale::new(&w, &mut shop).await;
    let proof = sent.paid(&w, &shop, 1).await;
    comes_to(&w, &mut shop, &proof).await;
    credits(&mut shop, &sent.record(&mover).0).await;
    let before = shop.payee_activity().await.unwrap().entries;
    assert!(before[0].acceptance_created_at_ms.is_none());
    let refs = vec![sent.request.request_hash];
    let kind = "paykit.payment_request_acceptance";
    let accepted = w.sign_as(&w.alice, "wallet", &w.bob, kind, refs, Map::new());
    comes_to(&w, &mut shop, &accepted).await;
    let before = shop.payee_activity().await.unwrap().entries;
    assert!(before[0].acceptance_created_at_ms.is_some());
    let backup = shop.backup().await.unwrap();
    let restored = put_back(&w, &w.bob, &store(), &backup).await;
    let now = restored.payee_activity().await.unwrap().entries;
    assert_eq!(now, before);
}

/// The Homeserver lost the file of a payment that moved. An app restored from an earlier backup
/// shows the payment by its copy, and doesn't count it among those not loaded.
#[tokio::test]
async fn test_after_restore_copy_shows_a_payment_whose_file_is_lost() {
    let w = World::new();
    let mut shop = w.shop().await;
    let mut wallet = w.wallet("wallet").await;
    let over_ms = w.clock.now_ms() + DAY_MS;
    let (once, _) = Box::pin(paid_request(&w, &mut shop, &mut wallet, ON, [0x61; 32])).await;
    let backup = wallet.backup().await.unwrap();
    let before = wallet.requests().await.unwrap().entries;
    let payer = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
    let record = payer.key(&natural_key::request_record(
        &once.payee,
        &once.request_hash,
    ));
    w.clock.advance_ms(MONTH_MS);
    payer.run(&[(record, over_ms)]);
    let file = payer.files_of(&payer.root().unwrap(), &record).remove(0);
    payer.lose(Kind::Records, &file);
    for (mut app, shown, not_loaded) in [
        (w.wallet("later").await, 0, 1),
        (put_back(&w, &w.alice, &store(), &backup).await, 1, 0),
    ] {
        read(&mut app).await;
        idle(&w, &mut app).await;
        let listed = app.requests().await.unwrap();
        assert_eq!((listed.len(), listed.not_loaded), (shown, not_loaded));
        assert_eq!(listed.entries[..], before[..shown]);
        assert_eq!(copies(&app).await, shown);
    }
}

/// A faulty own app writes a payment's record at a key where it doesn't belong, over another
/// payment's record, and under a policy that isn't Paykit's. The wallet takes none of them, and so
/// keeps no copy: its lists, and those of an app restored from its backup, show both payments.
#[tokio::test]
async fn test_after_restore_record_that_belongs_elsewhere_gets_no_copy() {
    let w = World::new();
    let mut shop = w.shop().await;
    let mut wallet = w.wallet("wallet").await;
    let (first, _) = Box::pin(paid_request(&w, &mut shop, &mut wallet, ON, [0x61; 32])).await;
    let (second, _) = Box::pin(paid_request(&w, &mut shop, &mut wallet, ON, [0x62; 32])).await;
    read(&mut wallet).await;
    let before = wallet.requests().await.unwrap().entries;
    assert_eq!((before.len(), copies(&wallet).await), (2, 2));

    let faulty = Mover::join(&w, &w.alice, "faulty", Side::Payer, &wallet);
    let natural =
        |request: &RequestRef| natural_key::request_record(&request.payee, &request.request_hash);
    let value = faulty.value(&faulty.key(&natural(&first))).unwrap();
    let mut policy = Collection::PayerActivity.fixed_policy();
    policy.write_scopes.push("paykit_request".into());
    let of_another_policy = DispatchCollection::new(Collection::PayerActivity.name(), policy);
    // What the wallet holds of each: nothing, no value, and the one it trusts.
    for (target, holds) in [
        (RecordTarget::new(of_another_policy, &natural(&first)), None),
        (Side::Payer.record(b"elsewhere"), Some(false)),
        (Side::Payer.record(&natural(&second)), Some(true)),
    ] {
        faulty.overwrite(&target, &value);
        read(&mut wallet).await;
        let key = wallet.app().record_key(&target).unwrap();
        let held = wallet.app().shared_record(&key).await.unwrap();
        assert!(held.as_ref().is_none_or(|held| held.flagged));
        assert_eq!(held.map(|held| held.content.value().is_some()), holds);
        assert_eq!(copies(&wallet).await, 2);
        assert_eq!(wallet.requests().await.unwrap().entries.len(), 2);
    }
    let backup = wallet.backup().await.unwrap();
    let restored = put_back(&w, &w.alice, &store(), &backup).await;
    let shown = restored.requests().await.unwrap().entries;
    let paid = |list: &[paykit_sdk::RequestView]| {
        list.iter()
            .map(|one| (one.request.request_hash, one.status.clone()))
            .collect::<Vec<_>>()
    };
    assert_eq!(paid(&shown), paid(&before));
}

/// After a provider loss only an app that was off since before a Billing Period moved brings the
/// request's record, without the note of the period. A wallet restored then has the note from its
/// backup, and shows the period as paid also while the Homeserver doesn't give its file.
#[tokio::test]
async fn test_after_restore_older_record_after_a_loss_hides_no_paid_period() {
    let w = World::new();
    let mut shop = w.shop().await;
    let mut wallet = w.wallet("wallet").await;
    let subscribed = subscribed_to(&w, &mut shop, &mut wallet, monthly());
    let (monthly, _) = Box::pin(subscribed).await;
    let mut tablet = w.wallet("tablet").await;
    read(&mut tablet).await;
    let mut phone = w.wallet("phone").await;
    let period = by_policy(&mut phone, &monthly, january()).await;
    assert!(matches!(period, Ok(PayOutcome::Paid { .. })), "{period:?}");

    w.clock.set_ms(january().ends_at + MOVES_AFTER_MS);
    let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
    let request = natural_key::request_record(&monthly.payee, &monthly.request_hash);
    mover.note(&request, &[january()]);
    let of_january = mover.key(&period_natural(&monthly, january()));
    mover.run(&[(of_january, january().ends_at)]);
    read(&mut wallet).await;
    let backup = wallet.backup().await.unwrap();
    drop((wallet, phone));

    declare_loss(&w);
    follow_loss(&mut tablet).await;
    let mut restored = put_back(&w, &w.alice, &store(), &backup).await;
    follow_loss(&mut restored).await;
    let key = mover.key(&request);
    let held = restored.app().shared_record(&key).await.unwrap().unwrap();
    let held = ActivityRecord::read(
        held.content.value().unwrap(),
        &mover.own(),
        ActivitySide::Payer,
    );
    assert!(held.unwrap().paid_periods.is_empty());
    let shown = restored.requests().await.unwrap();
    let [subscription] = &shown.entries[..] else {
        panic!("{:?}", shown.entries);
    };
    let noted = |period: &&paykit_sdk::PeriodView| period.billing_period == january();
    let shown = subscription.periods.iter().find(noted);
    assert!(shown.is_some_and(|period| period.paid), "{shown:?}");
}

/// Alice's wallet can't make its newest backup and its phone is lost, so a new phone restores the
/// one before. What was paid and ended since isn't in it: while the new phone's Dispatch and
/// Homeserver give no answer it pays nothing and says that its lists aren't complete, and once
/// they answer it shows each payment made once, with the original receipts, and the Allowance
/// ended, and its own backups work again (Paykit spec 7.2, "What a restore loses").
#[tokio::test]
async fn test_after_restore_previous_backup_pays_nothing_a_second_time() {
    let (w, mut wallet, mut shop, grant) = Box::pin(first_grant()).await;
    let subscribed = subscribed_to(&w, &mut shop, &mut wallet, monthly());
    let (monthly, _) = Box::pin(subscribed).await;
    let january = january();
    let paid = Box::pin(wallet.pay_period(&monthly, &january, PayOptions::default())).await;
    assert!(matches!(paid.outcome, Ok(PayOutcome::Paid { .. })));
    let first = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    read(&mut wallet).await;
    let paid = Box::pin(wallet.pay_under_allowance(&first, &grant)).await;
    assert!(matches!(paid.outcome, Ok(PayOutcome::Paid { .. })));
    let open = request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
    read(&mut wallet).await;
    credit_all(&mut shop).await;
    read(&mut wallet).await;
    let b1 = wallet.backup().await.unwrap();

    // Paid and ended after that backup.
    let paid = Box::pin(wallet.pay_request(&open, PayOptions::default())).await;
    assert!(matches!(paid.outcome, Ok(PayOutcome::Paid { .. })));
    w.clock.set_ms(february().starts_at);
    let february = february();
    read(&mut wallet).await;
    let paid = Box::pin(wallet.pay_period(&monthly, &february, PayOptions::default())).await;
    assert!(matches!(paid.outcome, Ok(PayOutcome::Paid { .. })));
    wallet.end_allowance(&grant).await.unwrap();
    read(&mut shop).await;
    credit_all(&mut shop).await;
    read(&mut wallet).await;
    let ended = wallet.allowance(&grant).await.unwrap();
    assert_eq!(ended.status, AllowanceStatus::Ended);
    assert!(!ended.end_not_recorded);
    let receipts = wallet.receipts(ReceiptsOf::All).await.unwrap().entries;
    assert_eq!(receipts.len(), 4);

    // The next backup doesn't fit a restore's one commit: it is refused and the wallet goes on.
    for row in 0..3 {
        let write = LocalWrite::Put {
            key: format!("zz/{row}").into_bytes(),
            value: vec![b'0'; 12 << 20],
        };
        let app = wallet.app_mut();
        app.protocol_commit("paykit", &[write]).await.unwrap();
    }
    let refused = wallet.backup().await.unwrap_err();
    assert!(
        matches!(
            &refused,
            PaykitError::Client(AppError::Store(StoreError::TooLarge { .. }))
        ),
        "{refused:?}"
    );
    read(&mut wallet).await;
    assert!(wallet.requests().await.unwrap().complete);
    let calls = w.rail.all_pay_calls();
    assert_eq!(payments(&w), 4);
    drop(wallet);

    // A new phone restores the backup before, with its Dispatch and the Homeserver silent.
    w.router.remove(w.alice.origin());
    w.homeserver.set_down(true);
    let mut wallet = put_back(&w, &w.alice, &store(), &b1).await;
    assert!(wallet.receive(None).await.is_err());
    for request in [&first, &open] {
        let by_hand = Box::pin(wallet.pay_request(request, PayOptions::default())).await;
        let by_hand = by_hand.outcome.unwrap_err();
        assert!(
            matches!(by_hand.refusal(), Some(Refusal::IdentityUnavailable(_))),
            "{by_hand:?}"
        );
        let automatic = Box::pin(wallet.pay_under_allowance(request, &grant)).await;
        assert!(automatic.outcome.is_err());
    }
    for period in [&january, &february] {
        let by_hand = Box::pin(wallet.pay_period(&monthly, period, PayOptions::default())).await;
        assert!(by_hand.outcome.is_err());
        assert!(by_policy(&mut wallet, &monthly, *period).await.is_err());
    }
    assert!(wallet.resume_payments().await.is_err());
    assert_eq!(w.rail.all_pay_calls(), calls);

    let shown = wallet.requests().await.unwrap();
    assert!(!shown.complete);
    let listed: Vec<_> = shown.iter().map(|one| one.request).collect();
    assert!(!listed.contains(&open), "shown as due, paid since");
    assert_eq!(listed.len(), 2);
    for one in shown.iter() {
        let expected = if one.recurring {
            RequestStatus::Held
        } else {
            RequestStatus::Paid
        };
        assert_eq!(one.status, expected);
        let periods: Vec<_> = one.periods.iter().collect();
        assert!(periods.iter().all(|period| period.paid));
        assert_eq!(periods.len(), usize::from(one.recurring));
    }
    assert!(!wallet.receipts(ReceiptsOf::All).await.unwrap().complete);
    let allowances = wallet.allowances().await.unwrap();
    assert!(allowances.is_empty() && !allowances.complete);

    // Both answer again.
    w.router.add_dispatch(w.alice.origin(), w.alice.dispatch());
    w.homeserver.set_down(false);
    read(&mut wallet).await;
    wallet.finish_restore().await.unwrap();
    recovered(
        &w,
        &mut wallet,
        [&first, &open],
        &monthly,
        &grant,
        &receipts,
    )
    .await;
    assert_eq!(w.rail.all_pay_calls(), calls);

    // Its own backup is made, and restores again.
    let b2 = wallet.backup().await.unwrap();
    drop(wallet);
    let mut wallet = put_back(&w, &w.alice, &store(), &b2).await;
    read(&mut wallet).await;
    wallet.finish_restore().await.unwrap();
    recovered(
        &w,
        &mut wallet,
        [&first, &open],
        &monthly,
        &grant,
        &receipts,
    )
    .await;
    assert_eq!(w.rail.all_pay_calls(), calls);
}

/// `shop` credits every payment it holds a proof of.
async fn credit_all(shop: &mut Paykit) {
    read(shop).await;
    for one in shop.payee_activity().await.unwrap().iter() {
        let periods = one.periods.iter().filter(|period| !period.credited);
        let periods = periods.map(|period| period.record);
        let request = (one.status == PayeeStatus::ProofReceived).then_some(one.record);
        for record in periods.chain(request) {
            shop.confirm_payment(&record).await.unwrap().unwrap();
        }
    }
}

/// `wallet` shows both requests and both Billing Periods paid once with `receipts`, the Allowance
/// ended, and pays none of them or anything under it again.
async fn recovered(
    w: &World,
    wallet: &mut Paykit,
    requests: [&RequestRef; 2],
    monthly: &RequestRef,
    grant: &[u8; 32],
    receipts: &[paykit_sdk::ReceivedReceipt],
) {
    let shown = wallet.requests().await.unwrap();
    assert!(shown.complete);
    assert_eq!(shown.len(), 3);
    for request in requests {
        let one: Vec<_> = shown.iter().filter(|one| one.request == *request).collect();
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].status, RequestStatus::Paid);
    }
    let subscription = shown.iter().find(|one| one.request == *monthly).unwrap();
    let periods: Vec<_> = subscription
        .periods
        .iter()
        .map(|period| (period.billing_period, period.paid))
        .collect();
    assert_eq!(periods, [(january(), true), (february(), true)]);
    let now = wallet.receipts(ReceiptsOf::All).await.unwrap();
    assert!(now.complete);
    assert_eq!(now.entries, receipts);
    let allowance = wallet.allowance(grant).await.unwrap();
    assert_eq!(allowance.status, AllowanceStatus::Ended);
    for request in requests {
        let again = Box::pin(wallet.pay_request(request, PayOptions::default())).await;
        assert_eq!(
            again.outcome.unwrap_err().refusal(),
            Some(&Refusal::AlreadyPaid)
        );
        let automatic = Box::pin(wallet.pay_under_allowance(request, grant)).await;
        assert!(automatic.outcome.is_err());
    }
    for period in [january(), february()] {
        let again = Box::pin(wallet.pay_period(monthly, &period, PayOptions::default())).await;
        assert!(again.outcome.is_err());
        assert!(by_policy(wallet, monthly, period).await.is_err());
    }
    assert_eq!(payments(w), 4);
}
