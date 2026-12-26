//! The payer's side: what alice's wallet does with a request it has no record of, or a copy of
//! one whose record is deleted (Paykit spec 6.1, 7).

use std::sync::Arc;

use paykit_lib::bodies::{ListEndpoint, PrivatePaymentList};
use paykit_lib::derive::natural_key;
use paykit_lib::periods::PeriodRef;
use paykit_lib::records::{ActivityRecord, ActivitySide};
use paykit_lib::{AttemptId, PaymentEndpointPayload};
use paykit_sdk::rail::Behaviour;
use paykit_sdk::{
    AppScopes, HistoryWork, PayOptions, PayOutcome, Paykit, PaykitBackup, PaykitConfig, Rail,
    Refusal, RequestRef, RequestStatus, UnrequestedPayment, MAX_OPEN_REQUESTS_PER_SENDER,
};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::store::StateStore;
use pubky_dispatch_client::testing::TestSigner;
use pubky_dispatch_client::transport::Transport;
use pubky_dispatch_core::claims::ClaimStatus;
use pubky_dispatch_core::enc::b64;
use pubky_dispatch_core::message::MessagePlaintext;
use pubky_dispatch_core::records::DAY_MS;

use super::format::{Kind, Side};
use super::mover::{json, Mover, MOVES_AFTER_MS};
use super::periods::by_user;
use super::{
    a_month_on, by_hand, by_hand_over, day_0, doubt, idle, idle_at, payments, pays_by_itself, read,
    wallet_at, works, Folder, NoFolder, Sent, MONTH_MS, OLD_MS,
};
use crate::common::{
    btc, draft, endpoint, inject_value_sealed_at, list_version, reconcile_listed, refuse_writes,
    request_from, store, FinishRestore, ListsStore, ReadHook, World,
};
use crate::open_requests::{requests, told};
use crate::over_a_delete::{keys_from, receipt_naming, receipt_of_period};
use crate::period_payments::{january, monthly, subscribed_to};
use crate::stored::kept;

const HOUR_MS: u64 = 3_600_000;

/// `sent` comes again more than a year on, to a wallet that alice joined just then. The service
/// has forgotten its claim: that takes 400 days from its last entry (Dispatch spec 6.3).
pub(super) async fn a_year_on(w: &World, sent: &Sent) -> Paykit {
    w.clock.set_ms(sent.at_ms + 400 * DAY_MS + MONTH_MS);
    renew_shop(w);
    let mut later = w.wallet("later").await;
    sent.comes_to(w, &mut later).await;
    later
}

/// While nothing of alice's ever moved, an old request that comes only now is for her to pay all
/// the same: the date decides, not the history. She sees no warning, and nothing is looked up
/// (Paykit spec 6.1, "A request that arrives").
#[tokio::test]
async fn test_history_old_request_is_paid_by_hand_where_nothing_ever_moved() {
    for itself in [true, false] {
        let w = World::new();
        let _shop = w.shop().await;
        let folder = NoFolder::of(&w);
        let mut wallet = wallet_at(&w, "wallet", Arc::clone(&folder)).await;
        let sent = Sent::new(&w, "old", None);
        w.clock.advance_ms(OLD_MS);
        sent.comes_to(&w, &mut wallet).await;
        let shown = wallet.request(&sent.request).await.unwrap();
        assert_eq!(shown.status, RequestStatus::Open);
        assert!(shown.manual_only);
        if itself {
            assert!(!pays_by_itself(&mut wallet, &sent.request).await);
            assert_eq!(payments(&w), 0);
        } else {
            let options = PayOptions::default();
            let paid = by_hand_over(&*folder, &mut wallet, &sent.request, options).await;
            paid.unwrap();
            assert_eq!(payments(&w), 1);
        }
        assert!(!folder.asked());
    }
}

/// Another own app deleted the record of a paid request and filed nothing. No history says that
/// anything moved, and the claim is gone too when the request comes again: it isn't paid a second
/// time by itself.
#[tokio::test]
async fn test_history_paid_request_deleted_without_a_file_is_not_paid_again_by_itself() {
    let (w, _shop, mut wallet) = day_0().await;
    let sent = Sent::new(&w, "paid", None);
    sent.comes_to(&w, &mut wallet).await;
    by_hand(&w, &mut wallet, &sent.request).await.unwrap();
    let other = Mover::join(&w, &w.alice, "other", Side::Payer, &wallet);
    w.clock.advance_ms(MONTH_MS);
    let (record, _) = sent.payer_record(&other);
    let deleted = other.delete_if(&record, other.version(&record), Vec::new());
    deleted.unwrap();
    let mut later = a_year_on(&w, &sent).await;
    assert!(!pays_by_itself(&mut later, &sent.request).await);
    assert_eq!(payments(&w), 1);
}

/// The wallet read a request in time, but the service refused the record, and the wallet kept the
/// request for a later write. By then it is old, and the cursor has passed it: it is for the user
/// to pay.
#[tokio::test]
async fn test_history_request_kept_until_it_is_old_is_paid_by_hand() {
    for itself in [true, false] {
        let (w, _shop, mut wallet) = day_0().await;
        let sent = Sent::new(&w, "kept", None);
        refuse_writes(&w.alice, 2);
        w.deliver(
            &w.bob,
            "shop",
            &w.alice,
            &[wallet.app_id()],
            &sent.plaintext,
        );
        wallet.receive(None).await.unwrap();
        assert_eq!(kept(&wallet, "se/").await.len(), 1);
        w.clock.advance_ms(OLD_MS);
        read(&mut wallet).await;
        assert!(kept(&wallet, "se/").await.is_empty());
        if itself {
            assert!(!pays_by_itself(&mut wallet, &sent.request).await);
            assert_eq!(payments(&w), 0);
        } else {
            by_hand(&w, &mut wallet, &sent.request).await.unwrap();
            assert_eq!(payments(&w), 1);
        }
    }
}

/// A request less than 30 days old is new, with a history record too, and needs no look-up.
#[tokio::test]
async fn test_history_young_request_is_paid_by_itself_without_a_look_up() {
    let w = World::new();
    let _shop = w.shop().await;
    let folder = NoFolder::of(&w);
    let mut wallet = wallet_at(&w, "wallet", Arc::clone(&folder)).await;
    let _mover = a_month_on(&w, &mut wallet).await;
    let sent = Sent::new(&w, "young", None);
    w.clock.advance_ms(OLD_MS - HOUR_MS);
    sent.comes_to(&w, &mut wallet).await;
    assert!(pays_by_itself(&mut wallet, &sent.request).await);
    assert_eq!(payments(&w), 1);
    assert!(!folder.asked());
}

/// An older one is never paid by itself, although the index lists nothing of it: at the wallet
/// that got it, and at another one that reads the first one's record.
#[tokio::test]
async fn test_history_old_request_is_never_paid_by_itself_where_records_moved() {
    let (w, _shop, mut wallet) = day_0().await;
    let mut phone = w.wallet("phone").await;
    let sent = Sent::new(&w, "old", None);
    let _mover = a_month_on(&w, &mut wallet).await;
    sent.comes_to(&w, &mut wallet).await;
    assert!(!pays_by_itself(&mut wallet, &sent.request).await);
    sent.comes_to(&w, &mut phone).await;
    assert!(!pays_by_itself(&mut phone, &sent.request).await);
    assert_eq!(payments(&w), 0);
}

/// A record moves only after its deadline, so a request that can still be paid never moved. By
/// hand its claim decides, with no look-up and no warning, also at a wallet without the folder
/// (Paykit spec 6.1, "Not here").
#[tokio::test]
async fn test_history_old_request_before_its_deadline_is_paid_by_its_claim() {
    let w = World::new();
    let _shop = w.shop().await;
    let folder = NoFolder::of(&w);
    let mut wallet = wallet_at(&w, "wallet", Arc::clone(&folder)).await;
    let sent = Sent::new(&w, "old", Some(w.clock.now_ms() + 2 * MONTH_MS));
    let _mover = a_month_on(&w, &mut wallet).await;
    sent.comes_to(&w, &mut wallet).await;
    assert!(!pays_by_itself(&mut wallet, &sent.request).await);
    let options = PayOptions::default();
    let paid = by_hand_over(&*folder, &mut wallet, &sent.request, options).await;
    paid.unwrap();
    assert_eq!(payments(&w), 1);
    assert!(!folder.asked());
}

/// Without a deadline only the folder can say that nobody paid it. Where no index lists the
/// request, however old it is, it is open and its user pays it with no warning. A wallet that
/// can't tell doesn't show it as open, and its user pays it over the doubt.
#[tokio::test]
async fn test_history_old_request_without_a_deadline_is_looked_up_by_hand() {
    for folder in [Folder::There, Folder::Away, Folder::NotApproved] {
        let w = World::new();
        let _shop = w.shop().await;
        let own = NoFolder::of(&w);
        own.says(folder);
        let mut wallet = wallet_at(&w, "wallet", Arc::clone(&own)).await;
        let sent = Sent::new(&w, "old", None);
        let _mover = a_month_on(&w, &mut wallet).await;
        sent.comes_to(&w, &mut wallet).await;
        idle_at(&*own, &mut wallet).await;
        assert!(!pays_by_itself(&mut wallet, &sent.request).await);
        let shown = wallet.request(&sent.request).await.unwrap().status;
        let mut options = PayOptions::default();
        if folder == Folder::There {
            assert_eq!(shown, RequestStatus::Open);
        } else {
            assert_ne!(shown, RequestStatus::Open);
            let untold = by_hand_over(&*own, &mut wallet, &sent.request, options.clone()).await;
            let seen = doubt(untold);
            options = options.with_may_be_paid_confirmed(seen);
        }
        by_hand_over(&*own, &mut wallet, &sent.request, options)
            .await
            .unwrap();
        assert_eq!(payments(&w), 1);
    }
}

/// A request that bob cancelled or alice rejected before anyone tried to pay it moved like that.
/// When it comes again the file says so: nobody pays it, and its record gets what it lacks.
#[tokio::test]
async fn test_history_request_stopped_before_it_moved_is_not_paid() {
    for (by_bob, stop, refusal) in [
        (true, "cancellation", Refusal::Cancelled),
        (false, "response", Refusal::Rejected),
    ] {
        let (w, _shop, mut wallet) = day_0().await;
        let sent = Sent::new(&w, "stopped", None);
        sent.comes_to(&w, &mut wallet).await;
        match by_bob {
            true => {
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
            }
            false => {
                let rejected = wallet.reject_request(&sent.request, None).await;
                rejected.unwrap();
            }
        }
        let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
        w.clock.advance_ms(MONTH_MS);
        let record = sent.payer_record(&mover);
        mover.run(&[record]);
        let mut later = w.wallet("later").await;
        sent.comes_to(&w, &mut later).await;
        assert!(!pays_by_itself(&mut later, &sent.request).await);
        assert_eq!(by_hand(&w, &mut later, &sent.request).await, Err(refusal));
        idle(&w, &mut later).await;
        let held = json(&mover.value(&record.0).unwrap());
        assert!(!held[stop].is_null(), "{stop}");
        assert_eq!(payments(&w), 0);
    }
}

/// A part of the index was lost. A request from before that isn't listed may have been in it, so
/// its user pays it over the doubt. One from after can't have been, and is paid as if nothing
/// had happened, however old it is by then.
#[tokio::test]
async fn test_history_lost_part_leaves_the_doubt_for_earlier_requests_alone() {
    let (w, _shop, mut wallet) = day_0().await;
    let before = Sent::new(&w, "before", None);
    let other = Sent::new(&w, "other", None);
    other.comes_to(&w, &mut wallet).await;
    by_hand(&w, &mut wallet, &other.request).await.unwrap();
    let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
    w.clock.advance_ms(MONTH_MS);
    let record = other.payer_record(&mover);
    mover.run(&[record]);
    mover.lose_part(&record.0, w.clock.now_ms());
    let after = Sent::new(&w, "after", None);
    w.clock.advance_ms(MONTH_MS);
    let mut later = w.wallet("later").await;
    for (sent, doubted) in [(&before, true), (&after, false)] {
        sent.comes_to(&w, &mut later).await;
        assert!(!pays_by_itself(&mut later, &sent.request).await);
        let paid = by_hand(&w, &mut later, &sent.request).await;
        match doubted {
            true => {
                doubt(paid);
            }
            false => paid.unwrap(),
        }
    }
    assert_eq!(payments(&w), 2);
}

/// A request that moved unpaid is sent again to the wallet that still has its copy. The copy goes
/// once the wallet has read the file, so the request opens its record again, for its user alone.
#[tokio::test]
async fn test_history_request_sent_again_opens_its_record_from_the_copy() {
    let (w, _shop, mut wallet) = day_0().await;
    let sent = Sent::new(&w, "unpaid", None);
    sent.comes_to(&w, &mut wallet).await;
    let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
    w.clock.advance_ms(MONTH_MS);
    let record = sent.payer_record(&mover);
    mover.run(&[record]);
    read(&mut wallet).await;
    assert!(mover.value(&record.0).is_none());
    sent.comes_to(&w, &mut wallet).await;
    let held = json(&mover.value(&record.0).unwrap());
    assert_eq!(held["manual_only"], true);
    idle(&w, &mut wallet).await;
    assert!(wallet.request(&sent.request).await.is_ok());
    assert!(!pays_by_itself(&mut wallet, &sent.request).await);
    doubt(by_hand(&w, &mut wallet, &sent.request).await);
    assert_eq!(payments(&w), 0);
}

/// What keeps a request from opening a record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeptOut {
    /// Its sender is flagged.
    Flagged,
    /// Its sender has as many open requests as the wallet takes.
    Full,
    Nothing,
}

/// A request sent again over a copy whose record is deleted is judged as any that opens its
/// record: by the spam rule, and by the bound on open requests, in which it counts from then on
/// (Paykit spec 8.1, "Requests not yet accepted"; Paykit wire 4.1).
#[tokio::test]
async fn test_history_request_sent_again_is_judged_as_any_that_opens_its_record() {
    for kept_out in [KeptOut::Flagged, KeptOut::Full, KeptOut::Nothing] {
        let (w, _shop, first) = day_0().await;
        let lists = Arc::new(ListsStore::default());
        let scopes = AppScopes::new().pay().contacts().build().unwrap();
        let store = Arc::clone(&lists) as Arc<dyn StateStore>;
        let config = PaykitConfig::default();
        let mut wallet = w.join_with(&w.alice, "phone", scopes, config, store).await;
        wallet.app_mut().invite(&w.bob_id()).await.unwrap();
        let sent = Sent::new(&w, "unpaid", None);
        sent.comes_to(&w, &mut wallet).await;
        let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &first);
        w.clock.advance_ms(MONTH_MS);
        let record = sent.payer_record(&mover);
        mover.run(&[record]);
        read(&mut wallet).await;
        let bound = MAX_OPEN_REQUESTS_PER_SENDER;
        match kept_out {
            KeptOut::Flagged => lists.flag(&w.bob_id()),
            KeptOut::Full => requests(&w, &wallet, bound, "new"),
            KeptOut::Nothing => {}
        }
        sent.comes_to(&w, &mut wallet).await;
        let opened = mover.holds(&record.0);
        assert_eq!(opened, kept_out == KeptOut::Nothing, "{kept_out:?}");
        let told_of = told(&wallet).await.len();
        assert_eq!(told_of, usize::from(kept_out == KeptOut::Full));
        if opened {
            requests(&w, &wallet, bound - 1, "new");
            read(&mut wallet).await;
            assert!(told(&wallet).await.is_empty());
            requests(&w, &wallet, 1, "last");
            read(&mut wallet).await;
            assert_eq!(told(&wallet).await.len(), 1);
        }
    }
}

/// A request whose copy shows it paid, or rejected, is sent again. Its record is opened with all
/// that the copy holds, so nobody can pay it, also while no file can be read (Paykit spec 6.1, "A
/// copy over a delete" and "A request that arrives").
#[tokio::test]
async fn test_history_request_sent_again_stays_paid_or_rejected() {
    for (paid, holds, refusal) in [
        (true, "proof", Refusal::AlreadyPaid),
        (false, "response", Refusal::Rejected),
    ] {
        let w = World::new();
        let _shop = w.shop().await;
        let own = NoFolder::of(&w);
        let mut wallet = wallet_at(&w, "wallet", Arc::clone(&own)).await;
        let sent = Sent::new(&w, "answered", None);
        sent.comes_to(&w, &mut wallet).await;
        if paid {
            let options = PayOptions::default();
            let paid = by_hand_over(&*own, &mut wallet, &sent.request, options).await;
            paid.unwrap();
        } else {
            let rejected = wallet.reject_request(&sent.request, None).await;
            rejected.unwrap();
        }
        let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
        w.clock.advance_ms(MONTH_MS);
        let record = sent.payer_record(&mover);
        mover.run(&[record]);
        read(&mut wallet).await;
        sent.comes_to(&w, &mut wallet).await;
        let held = json(&mover.value(&record.0).unwrap());
        assert!(!held[holds].is_null(), "{holds}");
        assert_eq!(held["manual_only"], true, "{holds}");
        let options = PayOptions::default();
        let again = by_hand_over(&*own, &mut wallet, &sent.request, options).await;
        assert_eq!(again, Err(refusal));
        assert_eq!(payments(&w), u64::from(paid));
    }
}

/// A settled claim says that the request is paid, whatever became of its file.
#[tokio::test]
async fn test_history_settled_claim_says_paid_where_its_file_is_lost() {
    let (w, _shop, mut wallet) = day_0().await;
    let sent = Sent::new(&w, "paid", None);
    sent.comes_to(&w, &mut wallet).await;
    by_hand(&w, &mut wallet, &sent.request).await.unwrap();
    let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
    w.clock.advance_ms(MONTH_MS);
    let record = sent.payer_record(&mover);
    mover.run(&[record]);
    let file = mover.files_of(&mover.root().unwrap(), &record.0)[0];
    mover.lose(Kind::Records, &file);
    let mut later = w.wallet("later").await;
    sent.comes_to(&w, &mut later).await;
    assert!(!pays_by_itself(&mut later, &sent.request).await);
    let refused = by_hand(&w, &mut later, &sent.request).await;
    assert_eq!(refused, Err(Refusal::AlreadyPaid));
    assert_eq!(payments(&w), 1);
}

/// Bob's receipt comes after alice's payment moved. Her wallet verifies it by the proof in the
/// file, and writes the record back with it, paid as it was: over the delete, or as a new record
/// once the service has forgotten that.
#[tokio::test]
async fn test_history_receipt_brings_its_moved_payment_back() {
    for forgotten in [false, true] {
        let Paid {
            w,
            mut shop,
            wallet,
            mover,
            request,
            record,
        } = paid().await;
        mover.run(&[(record, 0)]);
        drop(wallet);
        if forgotten {
            w.alice.dispatch().drop_record(&record).unwrap();
        }
        let mut later = w.wallet("later").await;
        confirms(&mut shop).await;
        read(&mut later).await;
        assert!(!mover.holds(&record));
        idle(&w, &mut later).await;
        let held = json(&mover.value(&record).unwrap());
        assert!(!held["receipt"].is_null() && !held["proof"].is_null());
        let shown = later.request(&request).await.unwrap().status;
        assert_eq!(shown, RequestStatus::Paid);
        assert_eq!(payments(&w), 1);
        assert!(kept(&later, "pr/").await.is_empty());
    }
}

/// Another record is written after the wallet last read its feed, so its read of the payment's record
/// is ahead of that. The wallet reads the history record as well then, and brings the payment back
/// at once: at a busy identity there is always something newer.
#[tokio::test]
async fn test_history_receipt_brings_its_payment_back_ahead_of_the_feed() {
    let Paid {
        w,
        mut shop,
        wallet: _wallet,
        mover,
        record,
        ..
    } = paid().await;
    let value = mover.value(&record).unwrap();
    mover.run(&[(record, 0)]);
    let mut later = w.wallet("later").await;
    confirms(&mut shop).await;
    read(&mut later).await;
    mover.overwrite(&Side::Payer.record(b"another"), &value);
    works(&*w.homeserver, &mut later, HistoryWork::idle()).await;
    assert!(mover.holds(&record));
    assert!(kept(&later, "pr/").await.is_empty());
}

/// While alice's Homeserver is away, or one of the two files of her payment, the wallet can't tell
/// all that moved: it writes nothing and keeps the receipt, and places it once every file came.
#[tokio::test]
async fn test_history_receipt_waits_for_each_file_of_its_payment() {
    for missing in ["all", "one", "one for good"] {
        let Paid {
            w,
            mut shop,
            wallet: _wallet,
            mover,
            record,
            ..
        } = paid().await;
        // An own app stopped before the delete, and another moved the record later.
        let begun = mover.begin(&[(record, 0)]);
        let root = mover.write(&begun);
        mover.point(&begun, &root).unwrap();
        mover.write_again(&record);
        w.clock.advance_ms(MONTH_MS);
        mover.run(&[(record, 0)]);
        let files = mover.files_of(&mover.root().unwrap(), &record);
        assert_eq!(files.len(), 2);
        let own = NoFolder::of(&w);
        own.says(Folder::There);
        match missing {
            "all" => own.says(Folder::Away),
            "one" => own.holds_back(Side::Payer.path(Kind::Records, &files[1])),
            _ => mover.lose(Kind::Records, &files[1]),
        }
        let mut later = w.wallet("later").await;
        confirms(&mut shop).await;
        idle_at(&*own, &mut later).await;
        assert!(!mover.holds(&record), "{missing}");
        assert_eq!(kept(&later, "pr/").await.len(), 1);
        if missing == "one for good" {
            continue;
        }
        own.says(Folder::There);
        *own.held_back.lock().unwrap() = None;
        idle_at(&*own, &mut later).await;
        let held = json(&mover.value(&record).unwrap());
        assert!(!held["receipt"].is_null() && !held["proof"].is_null());
    }
}

/// Alice's wallet can't write while it waits for the key of a new data epoch. It goes on reading, and
/// brings her payment back with bob's receipt once the key comes.
#[tokio::test]
async fn test_history_receipt_waits_for_the_key_its_payment_is_sealed_with() {
    let Paid {
        w,
        mut shop,
        mut wallet,
        mover,
        record,
        ..
    } = paid().await;
    mover.run(&[(record, 0)]);
    confirms(&mut shop).await;
    read(&mut wallet).await;
    let epoch = wallet.app().data_epoch() + 1;
    w.alice.next_doc(|body| body.data_epoch = epoch).unwrap();
    wallet.app_mut().refresh_identity().await.unwrap();
    works(&*w.homeserver, &mut wallet, HistoryWork::idle()).await;
    wallet.receive(None).await.unwrap();
    assert!(!mover.holds(&record));
    assert_eq!(kept(&wallet, "pr/").await.len(), 1);
    keys_from(&w.alice, &wallet, epoch);
    idle(&w, &mut wallet).await;
    assert!(kept(&wallet, "pr/").await.is_empty());
    let held = wallet.app().shared_record(&record).await.unwrap().unwrap();
    assert!(!held.deleted && !json(held.content.value().unwrap())["receipt"].is_null());
}

/// A receipt that doesn't confirm the proof in the file, whether it names another one or carol signed
/// it, brings nothing back.
#[tokio::test]
async fn test_history_receipt_of_another_payment_brings_nothing_back() {
    let Paid {
        w,
        shop: _shop,
        mut wallet,
        mover,
        request,
        record,
    } = paid().await;
    let held = mover.value(&record).unwrap();
    let held = ActivityRecord::read(&held, &w.alice_id(), ActivitySide::Payer).unwrap();
    let proof = held.proof.unwrap();
    let attempt = wallet.payments().await.unwrap()[0].attempt_id;
    mover.run(&[(record, 0)]);
    let scopes = crate::credit_once::selling();
    let _hers = w.join(&w.carol, "shop", scopes).await;
    for (payee, named) in [(&w.bob, [8; 32]), (&w.carol, proof.hash())] {
        let refs = vec![named, request.request_hash];
        receipt_naming(&w, payee, &wallet, attempt, refs);
        idle(&w, &mut wallet).await;
        assert!(!mover.holds(&record));
    }
}

/// Bob's receipt names the attempt of alice's payment, which moved, but the hash of another proof
/// than the record holds, as after an own app sent one in a removed app's place. Her wallet has
/// nothing left to do with it once it has read the file, as over a record that is here: it brings
/// nothing back, keeps nothing and tells nothing, for every kind of payment (Paykit spec 7.3, "A
/// removed app's proof").
#[tokio::test]
async fn test_history_receipt_naming_a_new_proof_of_a_moved_payment_is_done_with() {
    for what in EVERY_KIND {
        let moved = moved_payment(what).await;
        let (w, mut later) = (&moved.w, moved.w.wallet("later").await);
        moved.receipt(&w.bob, &later, moved.attempt);
        read(&mut later).await;
        assert_eq!(kept(&later, "pr/").await.len(), 1, "{what:?}");
        assert!(kept(&later, "se/").await.is_empty(), "{what:?}");
        idle(w, &mut later).await;
        assert!(kept(&later, "pr/").await.is_empty(), "{what:?}");
        assert!(!moved.mover.holds(&moved.record), "{what:?}");
        assert!(later.notices().await.unwrap().is_empty(), "{what:?}");
        assert_eq!(payments(w), 1, "{what:?}");
    }
}

/// A receipt that names another attempt than the moved record's proof, or that somebody else than
/// the record's payee signed, isn't done with by that record: it waits for its 30 days.
#[tokio::test]
async fn test_history_receipt_of_another_attempt_or_sender_waits_over_a_moved_payment() {
    for (what, by_carol) in [
        (For::Request, false),
        (For::BillingPeriod, false),
        (For::NoRequest, true),
    ] {
        let moved = moved_payment(what).await;
        let (w, mut later) = (&moved.w, moved.w.wallet("later").await);
        let _hers = w
            .join(&w.carol, "shop", crate::credit_once::selling())
            .await;
        let (payee, attempt) = if by_carol {
            (&w.carol, moved.attempt)
        } else {
            (&w.bob, AttemptId::from_bytes([9; 16]))
        };
        moved.receipt(payee, &later, attempt);
        idle(w, &mut later).await;
        idle(w, &mut later).await;
        assert_eq!(kept(&later, "pr/").await.len(), 1, "{what:?}");
        assert!(!moved.mover.holds(&moved.record), "{what:?}");
    }
}

/// What alice paid bob for.
#[derive(Clone, Copy, Debug)]
enum For {
    Request,
    BillingPeriod,
    NoRequest,
}

const EVERY_KIND: [For; 3] = [For::Request, For::BillingPeriod, For::NoRequest];

/// A payment of alice's that moved without its receipt.
struct MovedPayment {
    w: World,
    _shop: Paykit,
    mover: Mover,
    record: [u8; 32],
    attempt: AttemptId,
    request: Option<RequestRef>,
    period: Option<PeriodRef>,
}

impl MovedPayment {
    /// `payee` sends `wallet` a receipt for `attempt` that names a proof no record holds.
    fn receipt(&self, payee: &TestSigner, wallet: &Paykit, attempt: AttemptId) {
        let mut refs = vec![[8; 32]];
        refs.extend(self.request.map(|request| request.request_hash));
        receipt_of_period(&self.w, payee, wallet, (attempt, self.period), refs);
    }
}

async fn moved_payment(what: For) -> MovedPayment {
    let (w, mut shop, mut wallet) = day_0().await;
    let mut request = None;
    let mut period = None;
    match what {
        For::Request => {
            let asked = draft("1", w.clock.now_ms());
            let asked = request_from(&mut shop, w.alice_id(), asked).await;
            read(&mut wallet).await;
            by_hand(&w, &mut wallet, &asked).await.unwrap();
            request = Some(asked);
        }
        For::BillingPeriod => {
            let (asked, _) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
            w.clock.set_ms(january().starts_at + DAY_MS);
            let options = PayOptions::default();
            let paid = by_user(&*w.homeserver, &mut wallet, &asked, january(), options).await;
            assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
            (request, period) = (Some(asked), Some(january()));
        }
        For::NoRequest => {
            let targets = [wallet.app_id()];
            w.list_to_alice(&mut shop, &targets, list_version(1, 1))
                .await;
            read(&mut wallet).await;
            assert!(pays_from_a_list(&w, &mut wallet).await);
        }
    }
    let attempt = wallet.payments().await.unwrap()[0].attempt_id;
    let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
    let record = if let (Some(request), Some(period)) = (&request, period) {
        let dated = super::periods::record(&mover, request, period);
        w.clock.set_ms(dated.1 + MOVES_AFTER_MS);
        super::periods::moves(&mover, request, period);
        dated.0
    } else {
        let natural = match &request {
            Some(request) => natural_key::request_record(&request.payee, &request.request_hash),
            None => natural_key::payer_payment_record(&w.alice_id(), &attempt),
        };
        w.clock.advance_ms(MONTH_MS);
        mover.run(&[(mover.key(&natural), 0)]);
        mover.key(&natural)
    };
    MovedPayment {
        w,
        _shop: shop,
        mover,
        record,
        attempt,
        request,
        period,
    }
}

/// Another own app of alice's brought her payment back and moved it again, after her later wallet
/// read the first file: before the wallet reads the record, or right after, where the service has
/// forgotten each delete. The wallet writes nothing over what it doesn't know of (Paykit spec 6.1,
/// "Joining").
#[tokio::test]
async fn test_history_receipt_brings_nothing_back_over_a_later_move() {
    for after_the_read in [false, true] {
        let Paid {
            w,
            mut shop,
            wallet: _wallet,
            mover,
            request,
            record,
        } = paid().await;
        let value = mover.value(&record).unwrap();
        mover.run(&[(record, 0)]);
        let on = store();
        let later = w.wallet_on("later", Arc::clone(&on)).await.app_id();
        let reads = Arc::new(ReadHook::new(Arc::clone(&w.router)));
        let through = Arc::clone(&reads) as Arc<dyn Transport>;
        let mut later = w.load_with_transport(&w.alice, on, later, through).await;
        confirms(&mut shop).await;
        read(&mut later).await;
        let mover = Arc::new(mover);
        let (moves, clock) = (Arc::clone(&mover), Arc::clone(&w.clock));
        let moves_again = move || {
            let natural = natural_key::request_record(&request.payee, &request.request_hash);
            moves.overwrite(&Side::Payer.record(&natural), &value);
            clock.advance_ms(MONTH_MS);
            moves.run(&[(record, 0)]);
        };
        if after_the_read {
            let service = Arc::clone(w.alice.dispatch());
            service.drop_record(&record).unwrap();
            reads.after_read(&format!("records/{}", b64(&record)), move || {
                moves_again();
                service.drop_record(&record).unwrap();
            });
        } else {
            moves_again();
        }
        works(&*w.homeserver, &mut later, HistoryWork::idle()).await;
        assert_eq!(reads.fired(), after_the_read);
        assert!(!mover.holds(&record), "after the read: {after_the_read}");
        assert_eq!(mover.files_of(&mover.root().unwrap(), &record).len(), 2);
    }
}

/// Another own app wrote over the delete of alice's payment what no app can open. Her app, which
/// has a copy of the payment, only its delete or nothing, writes nothing over it, before it reads
/// that write from the feed or after, and keeps the receipt (Paykit spec 6.1, "Joining").
#[tokio::test]
async fn test_history_receipt_brings_nothing_back_over_a_write_the_wallet_refuses() {
    for held in ["a copy", "a delete", "nothing"] {
        let Paid {
            w,
            mut shop,
            wallet,
            mover,
            request,
            record,
        } = paid().await;
        let natural = natural_key::request_record(&request.payee, &request.request_hash);
        let target = Side::Payer.record(&natural);
        let value = mover.value(&record).unwrap();
        mover.run(&[(record, 0)]);
        let mut app = match held {
            "a copy" => wallet,
            _ => w.wallet("later").await,
        };
        if held == "a delete" {
            // It comes back and moves again while the app is off.
            read(&mut app).await;
            mover.overwrite(&target, &value);
            w.clock.advance_ms(MONTH_MS);
            mover.run(&[(record, 0)]);
        }
        let mut tablet = w.wallet("tablet").await;
        confirms(&mut shop).await;
        read(&mut app).await;
        let copy = app.app().shared_record(&record).await.unwrap();
        let deleted = copy.map(|copy| (copy.deleted, copy.content.value().is_some()));
        assert_eq!(
            deleted,
            match held {
                "a copy" => Some((true, true)),
                "a delete" => Some((false, false)),
                _ => None,
            }
        );
        let elsewhere = [9; 32];
        inject_value_sealed_at(&w.alice, "tablet", &mut tablet, &target, b"{}", &elsewhere).await;
        let version = || w.alice.dispatch().record(&record).unwrap().state.version;
        let written = version();
        works(&*w.homeserver, &mut app, HistoryWork::idle()).await;
        assert_eq!(version(), written, "it holds {held}");
        idle(&w, &mut app).await;
        assert_eq!(version(), written, "it holds {held}");
        assert_eq!(kept(&app, "pr/").await.len(), 1);
    }
}

/// A request of bob's that alice paid by hand, a month on. Bob hasn't confirmed the payment.
struct Paid {
    w: World,
    shop: Paykit,
    wallet: Paykit,
    /// Moves alice's payments.
    mover: Mover,
    request: RequestRef,
    /// Her record of it.
    record: [u8; 32],
}

async fn paid() -> Paid {
    let (w, mut shop, mut wallet) = day_0().await;
    let asked = draft("1", w.clock.now_ms());
    let request = request_from(&mut shop, w.alice_id(), asked).await;
    read(&mut wallet).await;
    by_hand(&w, &mut wallet, &request).await.unwrap();
    read(&mut shop).await;
    let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
    let natural = natural_key::request_record(&request.payee, &request.request_hash);
    let record = mover.key(&natural);
    w.clock.advance_ms(MONTH_MS);
    Paid {
        w,
        shop,
        wallet,
        mover,
        request,
        record,
    }
}

/// Bob's `shop` confirms its one payment now, and sends alice the receipt.
async fn confirms(shop: &mut Paykit) {
    let sale = shop.payee_activity().await.unwrap()[0].record;
    assert!(shop.confirm_payment(&sale).await.unwrap().is_some());
}

/// A payment that failed on its claim was made after all, and its record is gone and in no file. The
/// whole index doesn't list it, and the wallet's entry alone shows whose the receipt is, which settles
/// the claim (Paykit spec 6.1, "A late message or payment"; 8.4).
#[tokio::test]
async fn test_history_receipt_settles_an_own_payment_whose_record_is_lost() {
    let (w, mut shop, mut wallet) = day_0().await;
    let mut asked = draft("1", w.clock.now_ms());
    asked.proposal_expires_at_ms = None;
    let request = request_from(&mut shop, w.alice_id(), asked).await;
    read(&mut wallet).await;
    w.rail.next(Behaviour::Fail);
    let options = PayOptions::default();
    let failed = wallet.pay_request(&request, options).await.outcome;
    let attempt = failed.unwrap().attempt_id();
    let backup = wallet.backup().await.unwrap();
    let mover = a_month_on(&w, &mut wallet).await;
    drop(wallet);
    let natural = natural_key::request_record(&request.payee, &request.request_hash);
    let record = mover.key(&natural);
    w.alice.dispatch().drop_record(&record).unwrap();
    let mut wallet = restored(&w, &w.alice, &backup).await;
    reconcile_listed(&mut wallet).await;
    wallet.finish_restore().await.unwrap();
    idle(&w, &mut wallet).await;
    w.rail.complete_after_failure(&attempt);
    let paid = wallet.resume_payments().await.unwrap();
    assert!(matches!(paid[..], [PayOutcome::Paid { .. }]), "{paid:?}");
    read(&mut wallet).await;
    read(&mut shop).await;
    let sale = shop.payee_activity().await.unwrap()[0].record;
    assert!(shop.confirm_payment(&sale).await.unwrap().is_some());
    read(&mut wallet).await;
    assert!(!mover.holds(&record));
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    let claim = wallet.app_mut().read_claim(&obligation).await.unwrap();
    assert_eq!(claim.unwrap().view.status, ClaimStatus::Settled);
}

/// A receipt for a request that no app of alice's ever had names no payment. Her wallet drops it
/// once it has the whole index, which lists nothing of that request, as where nothing ever moved.
/// One that can't tell keeps the receipt.
#[tokio::test]
async fn test_history_receipt_is_dropped_where_the_index_lists_no_payment_of_it() {
    for folder in [Folder::There, Folder::Away, Folder::NotApproved] {
        let w = World::new();
        let _shop = w.shop().await;
        let own = NoFolder::of(&w);
        own.says(folder);
        let mut wallet = wallet_at(&w, "wallet", Arc::clone(&own)).await;
        let unseen = Sent::new(&w, "unseen", None);
        let _mover = a_month_on(&w, &mut wallet).await;
        idle_at(&*own, &mut wallet).await;
        let refs = vec![[8; 32], unseen.request.request_hash];
        receipt_naming(&w, &w.bob, &wallet, AttemptId::from_bytes([9; 16]), refs);
        read(&mut wallet).await;
        let waiting = kept(&wallet, "pr/").await.len();
        assert_eq!(waiting, usize::from(folder != Folder::There));
    }
}

/// A payment by hand that failed leaves the request to its user, who tries again a month later
/// with no warning: no index lists the request, and its claim says that nothing was paid.
#[tokio::test]
async fn test_history_failed_payment_is_tried_again_without_a_warning() {
    let (w, _shop, mut wallet) = day_0().await;
    let sent = Sent::new(&w, "failed", None);
    sent.comes_to(&w, &mut wallet).await;
    w.rail.next(Behaviour::Fail);
    let options = PayOptions::default();
    let failed = wallet.pay_request(&sent.request, options).await.outcome;
    assert!(
        matches!(failed, Ok(PayOutcome::Failed { .. })),
        "{failed:?}"
    );
    let _mover = a_month_on(&w, &mut wallet).await;
    assert!(!pays_by_itself(&mut wallet, &sent.request).await);
    by_hand(&w, &mut wallet, &sent.request).await.unwrap();
    assert_eq!(payments(&w), 1);
}

/// Before the wallet has read the files it writes nothing, since its own copy may be older than
/// what moved. The payment is shown as paid all the same, and none is made again.
#[tokio::test]
async fn test_history_own_late_payment_writes_nothing_before_the_files_are_read() {
    let (w, mut wallet, mover, sent) = paid_after_all().await;
    assert!(!mover.holds(&sent.payer_record(&mover).0));
    let shown = wallet.request(&sent.request).await.unwrap().status;
    assert_eq!(shown, RequestStatus::Paid);
    assert!(!pays_by_itself(&mut wallet, &sent.request).await);
    assert!(by_hand(&w, &mut wallet, &sent.request).await.is_err());
    assert_eq!(payments(&w), 1);
}

/// Alice's wallet with a payment that failed, whose request moved, and that is paid after all.
async fn paid_after_all() -> (World, Paykit, Mover, Sent) {
    let (w, _shop, mut wallet) = day_0().await;
    let sent = Sent::new(&w, "late", Some(w.clock.now_ms() + DAY_MS));
    sent.comes_to(&w, &mut wallet).await;
    w.rail.next(Behaviour::Fail);
    let options = PayOptions::default();
    let failed = wallet.pay_request(&sent.request, options).await.outcome;
    let attempt = failed.unwrap().attempt_id();
    let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
    w.clock.advance_ms(MONTH_MS);
    mover.run(&[sent.payer_record(&mover)]);
    read(&mut wallet).await;
    w.rail.complete_after_failure(&attempt);
    wallet.reconcile().await.unwrap();
    read(&mut wallet).await;
    assert_eq!(payments(&w), 1);
    (w, wallet, mover, sent)
}

/// The inbox took the request in time, and the phone was off for a month. Nothing at its key then
/// says that there never was a record, and it is paid by itself as on time, whether or not records
/// were moved before (Paykit spec 6.1, "A request that arrives").
#[tokio::test]
async fn test_history_request_read_late_is_paid_by_itself() {
    for moved_before in [true, false] {
        let (w, _shop, mut wallet) = day_0().await;
        let mut phone = w.wallet("phone").await;
        if moved_before {
            a_month_on(&w, &mut wallet).await;
        }
        read(&mut phone).await;
        let sent = Sent::new(&w, "read late", None);
        w.deliver(&w.bob, "shop", &w.alice, &[phone.app_id()], &sent.plaintext);
        w.clock.advance_ms(MONTH_MS);
        read(&mut phone).await;
        let itself = pays_by_itself(&mut phone, &sent.request).await;
        assert!(itself, "moved before: {moved_before}");
        assert_eq!(payments(&w), 1);
    }
}

/// The same, where the wallet got it too, paid it, and its record moved meanwhile: the service
/// still has the delete, as the phone hasn't read it, and nothing is paid.
#[tokio::test]
async fn test_history_request_read_late_after_its_payment_moved_is_not_paid() {
    let (w, _shop, mut wallet) = day_0().await;
    let mut phone = w.wallet("phone").await;
    let sent = Sent::new(&w, "read late", None);
    w.deliver(&w.bob, "shop", &w.alice, &[phone.app_id()], &sent.plaintext);
    sent.comes_to(&w, &mut wallet).await;
    by_hand(&w, &mut wallet, &sent.request).await.unwrap();
    let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
    w.clock.advance_ms(MONTH_MS);
    mover.run(&[sent.payer_record(&mover)]);
    read(&mut phone).await;
    assert!(!pays_by_itself(&mut phone, &sent.request).await);
    let refused = by_hand(&w, &mut phone, &sent.request).await;
    assert_eq!(refused, Err(Refusal::AlreadyPaid));
    assert_eq!(payments(&w), 1);
}

/// A wallet restored from an old backup reads its feed again from there. What it finds then is
/// for its user to pay, however early the inbox took it.
#[tokio::test]
async fn test_history_request_read_again_after_a_restore_is_paid_by_hand() {
    let (w, _shop, mut wallet) = day_0().await;
    let mut phone = w.wallet("phone").await;
    let backup = phone.backup().await.unwrap();
    let sent = Sent::new(&w, "read again", None);
    sent.comes_to(&w, &mut phone).await;
    let _mover = a_month_on(&w, &mut wallet).await;
    drop(phone);
    let mut phone = restored(&w, &w.alice, &backup).await;
    read(&mut phone).await;
    phone.finish_restore().await.unwrap();
    assert!(!pays_by_itself(&mut phone, &sent.request).await);
    assert_eq!(payments(&w), 0);
}

/// The date is the signed one and the limit exact: new up to the last millisecond before 30
/// days, old from then on (Paykit spec 6.1).
#[tokio::test]
async fn test_history_request_is_old_at_30_days_to_the_millisecond() {
    for (age_ms, paid) in [(OLD_MS - 1, true), (OLD_MS, false)] {
        let (w, _shop, mut wallet) = day_0().await;
        let _mover = a_month_on(&w, &mut wallet).await;
        let sent = Sent::new(&w, "at the limit", None);
        w.clock.advance_ms(age_ms);
        sent.comes_to(&w, &mut wallet).await;
        let itself = pays_by_itself(&mut wallet, &sent.request).await;
        assert_eq!(itself, paid, "{age_ms}");
        assert_eq!(payments(&w), u64::from(paid));
    }
}

/// A phone reads an old request while its device clock is a month behind. That makes the request
/// no newer, as the service's time counts too: once the clock is right it isn't paid by itself.
/// Before, nothing is.
#[tokio::test]
async fn test_history_slow_device_clock_pays_no_old_request_by_itself() {
    let (w, _shop, mut wallet) = day_0().await;
    let kept = store();
    let app_id = w.wallet_on("phone", Arc::clone(&kept)).await.app_id();
    let _mover = a_month_on(&w, &mut wallet).await;
    let sent = Sent::new(&w, "slow clock", None);
    let clock = w.device_clock(sent.at_ms);
    w.clock.advance_ms(OLD_MS);
    let device = Arc::clone(&clock);
    let mut phone = w.load_on_clock(&w.alice, kept, app_id, device).await;
    sent.comes_to(&w, &mut phone).await;
    for now_ms in [clock.now_ms(), w.clock.now_ms()] {
        clock.set_ms(now_ms);
        read(&mut phone).await;
        assert!(!pays_by_itself(&mut phone, &sent.request).await);
    }
    assert_eq!(payments(&w), 0);
}

/// One that is a month ahead makes no new request old: the inbox took it in time, by the
/// service's own clock, and once the device clock is right it is paid by itself.
#[tokio::test]
async fn test_history_fast_device_clock_pays_a_new_request_by_itself() {
    let (w, _shop, mut wallet) = day_0().await;
    let kept = store();
    let app_id = w.wallet_on("phone", Arc::clone(&kept)).await.app_id();
    let _mover = a_month_on(&w, &mut wallet).await;
    let clock = w.device_clock(w.clock.now_ms() + MONTH_MS);
    let device = Arc::clone(&clock);
    let mut phone = w.load_on_clock(&w.alice, kept, app_id, device).await;
    let sent = Sent::new(&w, "fast clock", None);
    sent.comes_to(&w, &mut phone).await;
    assert!(!pays_by_itself(&mut phone, &sent.request).await);
    clock.set_ms(w.clock.now_ms());
    read(&mut phone).await;
    assert!(pays_by_itself(&mut phone, &sent.request).await);
    assert_eq!(payments(&w), 1);
}

/// A history record that can't be read still says that records may have moved: a later version
/// of its value, and one that isn't a history record at all.
#[tokio::test]
async fn test_history_unreadable_history_record_is_not_none() {
    for value in [
        &br#"{"v":2,"index":"soon"}"#[..],
        br#"{"v":1}"#,
        br#"{"v":1,"index":"short"}"#,
    ] {
        let (w, _shop, mut wallet) = day_0().await;
        let old = Sent::new(&w, "old", None);
        let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
        mover.overwrite_history(value);
        w.clock.advance_ms(OLD_MS + DAY_MS);
        old.comes_to(&w, &mut wallet).await;
        assert!(!pays_by_itself(&mut wallet, &old.request).await);
        assert_eq!(payments(&w), 0);
        // One that is new stays so.
        let young = Sent::new(&w, "young", None);
        young.comes_to(&w, &mut wallet).await;
        assert!(pays_by_itself(&mut wallet, &young.request).await);
        assert_eq!(payments(&w), 1);
    }
}

/// Neither does one count as none that the service shows in two versions, or that a wallet has
/// read and the service doesn't show any more.
#[tokio::test]
async fn test_history_doubtful_history_record_is_not_none() {
    for gone in [false, true] {
        let (w, _shop, mut wallet) = day_0().await;
        let old = Sent::new(&w, "old", None);
        let mover = a_month_on(&w, &mut wallet).await;
        let (dispatch, key) = (w.alice.dispatch(), mover.history_key());
        match gone {
            true => dispatch.drop_record(&key).unwrap(),
            false => dispatch
                .make_divergent(mover.app_id(), key, [9; 32])
                .unwrap(),
        }
        old.comes_to(&w, &mut wallet).await;
        assert!(!pays_by_itself(&mut wallet, &old.request).await, "{gone}");
        assert_eq!(payments(&w), 0);
    }
}

/// A request paid and moved long ago comes again, when the service has forgotten the claim too.
/// The file has the payer's own proof, so it is paid: nothing pays it, by itself or by hand.
#[tokio::test]
async fn test_history_moved_proof_says_paid_when_the_request_comes_again() {
    let (w, _shop, mut wallet) = day_0().await;
    let sent = Sent::new(&w, "paid", None);
    sent.comes_to(&w, &mut wallet).await;
    by_hand(&w, &mut wallet, &sent.request).await.unwrap();
    let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
    w.clock.advance_ms(MONTH_MS);
    mover.run(&[sent.payer_record(&mover)]);
    let mut later = a_year_on(&w, &sent).await;
    assert!(!pays_by_itself(&mut later, &sent.request).await);
    let again = by_hand(&w, &mut later, &sent.request).await;
    assert_eq!(again, Err(Refusal::AlreadyPaid));
    let shown = later.request(&sent.request).await.unwrap().status;
    assert_eq!(shown, RequestStatus::Paid);
    assert_eq!(payments(&w), 1);
}

/// The same while its file can't be read: nobody can say, so only the user pays, over the
/// doubt.
#[tokio::test]
async fn test_history_unreadable_file_leaves_the_doubt() {
    let (w, _shop, mut wallet) = day_0().await;
    let sent = Sent::new(&w, "paid", None);
    sent.comes_to(&w, &mut wallet).await;
    by_hand(&w, &mut wallet, &sent.request).await.unwrap();
    let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
    w.clock.advance_ms(MONTH_MS);
    let record = sent.payer_record(&mover);
    mover.run(&[record]);
    let file = mover.files_of(&mover.root().unwrap(), &record.0)[0];
    mover.lose(Kind::Records, &file);
    let mut later = a_year_on(&w, &sent).await;
    assert!(!pays_by_itself(&mut later, &sent.request).await);
    doubt(by_hand(&w, &mut later, &sent.request).await);
    assert_eq!(payments(&w), 1);
}

/// A wallet that was off holds an unpaid copy of a request that another one paid and that moved
/// since. It reads the delete alone: the copy is never paid, and never shown as still to pay.
#[tokio::test]
async fn test_history_unpaid_copy_of_a_moved_request_is_neither_paid_nor_open() {
    let (w, _shop, mut wallet) = day_0().await;
    let mut phone = w.wallet("phone").await;
    let sent = Sent::new(&w, "paid", None);
    sent.comes_to(&w, &mut wallet).await;
    read(&mut phone).await;
    let open = phone.request(&sent.request).await.unwrap().status;
    assert_eq!(open, RequestStatus::Open);
    by_hand(&w, &mut wallet, &sent.request).await.unwrap();
    let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
    w.clock.advance_ms(MONTH_MS);
    mover.run(&[sent.payer_record(&mover)]);
    read(&mut phone).await;
    let shown = phone.request(&sent.request).await.unwrap().status;
    let settled = [RequestStatus::Paid, RequestStatus::MayBePaid];
    assert!(settled.contains(&shown), "{shown:?}");
    assert!(!pays_by_itself(&mut phone, &sent.request).await);
    assert!(by_hand(&w, &mut phone, &sent.request).await.is_err());
    assert_eq!(payments(&w), 1);
    // The app that deleted the record did what it may: nobody is warned of it.
    assert!(phone.app().flagged_writes().await.unwrap().is_empty());
    assert!(phone.app().alarm().is_none());
}

/// A delete says that there was a record, however young the request is: the wallet that finds no
/// more than that doesn't pay it by itself.
#[tokio::test]
async fn test_history_deleted_record_of_a_young_request_existed() {
    let (w, _shop, mut wallet) = day_0().await;
    let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
    let sent = Sent::new(&w, "young", None);
    sent.comes_to(&w, &mut wallet).await;
    let (key, _) = sent.payer_record(&mover);
    let version = mover.version(&key);
    mover.delete_if(&key, version, Vec::new()).unwrap();
    let mut phone = w.wallet("phone").await;
    sent.comes_to(&w, &mut phone).await;
    assert!(!pays_by_itself(&mut phone, &sent.request).await);
    assert_eq!(payments(&w), 0);
}

/// A wallet restored from a backup from before the payment has the request unpaid. It moved
/// since, so nothing pays it again.
#[tokio::test]
async fn test_history_restore_from_before_the_payment_pays_nothing_again() {
    let (w, _shop, mut wallet) = day_0().await;
    let sent = Sent::new(&w, "paid", None);
    sent.comes_to(&w, &mut wallet).await;
    let backup = wallet.backup().await.unwrap();
    by_hand(&w, &mut wallet, &sent.request).await.unwrap();
    let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
    w.clock.advance_ms(MONTH_MS);
    mover.run(&[sent.payer_record(&mover)]);
    drop(wallet);
    let mut wallet = restored(&w, &w.alice, &backup).await;
    read(&mut wallet).await;
    wallet.finish_restore().await.unwrap();
    sent.comes_to(&w, &mut wallet).await;
    assert!(!pays_by_itself(&mut wallet, &sent.request).await);
    assert!(by_hand(&w, &mut wallet, &sent.request).await.is_err());
    let shown = wallet.request(&sent.request).await.unwrap().status;
    assert_ne!(shown, RequestStatus::Open);
    assert_eq!(payments(&w), 1);
}

/// A Private Payment List of 30 days ago that isn't here isn't used once records moved, though
/// it is still valid: the wallet waits for a newer one. While nothing moved it is used.
#[tokio::test]
async fn test_history_old_payment_list_that_isnt_here_is_not_used() {
    for moved in [false, true] {
        let (w, _shop, mut wallet) = day_0().await;
        let old = signed_list(&w, 1);
        match moved {
            true => {
                a_month_on(&w, &mut wallet).await;
            }
            false => w.clock.advance_ms(MONTH_MS),
        }
        let targets = [wallet.app_id()];
        w.deliver(&w.bob, "shop", &w.alice, &targets, &old);
        read(&mut wallet).await;
        assert_eq!(pays_from_a_list(&w, &mut wallet).await, !moved);
        // A new one is used in either case.
        let new = signed_list(&w, 2);
        w.deliver(&w.bob, "shop", &w.alice, &targets, &new);
        read(&mut wallet).await;
        assert!(pays_from_a_list(&w, &mut wallet).await);
    }
}

/// The `n`th Private Payment List of bob's shop for alice, signed now and valid for 90 days.
fn signed_list(w: &World, n: u64) -> MessagePlaintext {
    let offer = ListEndpoint {
        payload: PaymentEndpointPayload::new("lno1reusable").unwrap(),
        single_use: false,
    };
    let list = PrivatePaymentList {
        version: list_version(1, n),
        payment_endpoints: [(endpoint(REUSABLE), offer)].into(),
        expires_at: w.clock.now_ms() + 90 * DAY_MS,
    };
    let kind = "paykit.private_payment_list";
    w.sign_as(
        &w.bob,
        "shop",
        &w.alice,
        kind,
        vec![],
        list.to_body().unwrap(),
    )
}

const REUSABLE: &str = "btc-lightning-bolt12";

/// Whether alice's `wallet` pays bob without a request.
async fn pays_from_a_list(w: &World, wallet: &mut Paykit) -> bool {
    let options = PayOptions::default().with_endpoint(endpoint(REUSABLE));
    let payment = UnrequestedPayment::new(w.bob_id(), btc("0.0015")).with_options(options);
    let paid = wallet.pay_without_request(payment).await.outcome;
    matches!(paid, Ok(PayOutcome::Paid { .. }))
}

/// An app of `signer`'s as it was when it made `backup`.
pub(super) async fn restored(w: &World, signer: &TestSigner, backup: &PaykitBackup) -> Paykit {
    let backup = PaykitBackup::from_bytes(&backup.to_bytes().unwrap()).unwrap();
    let rail = Arc::clone(&w.rail) as Arc<dyn Rail>;
    let env = w.env(signer, store());
    Paykit::restore(env, PaykitConfig::default(), &backup, rail, w.timer())
        .await
        .unwrap()
}

/// An own app's word that a request is paid is no proof of it: neither the status it wrote nor
/// the record's place in the index says paid. The user pays it over the doubt.
#[tokio::test]
async fn test_history_own_word_in_a_file_is_no_proof_of_payment() {
    let (w, _shop, mut wallet) = day_0().await;
    let sent = Sent::new(&w, "unpaid", None);
    sent.comes_to(&w, &mut wallet).await;
    let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
    let record = sent.payer_record(&mover);
    let held = mover.value(&record.0).unwrap();
    let mut claims = ActivityRecord::read(&held, &w.alice_id(), ActivitySide::Payer).unwrap();
    claims.status = Some("paid".into());
    let target = Side::Payer.record(&sent.natural_key());
    mover.overwrite(&target, &claims.to_json().unwrap());
    w.clock.advance_ms(MONTH_MS);
    mover.run(&[record]);
    let mut later = a_year_on(&w, &sent).await;
    assert!(!pays_by_itself(&mut later, &sent.request).await);
    let seen = doubt(by_hand(&w, &mut later, &sent.request).await);
    let seen = PayOptions::default().with_may_be_paid_confirmed(seen);
    by_hand_over(&*w.homeserver, &mut later, &sent.request, seen)
        .await
        .unwrap();
    assert_eq!(payments(&w), 1);
}

/// The service has forgotten the delete too, so a wallet that was off for months finds its
/// unpaid copy's record gone, with nothing that says why. It doesn't pay on that copy.
#[tokio::test]
async fn test_history_copy_whose_delete_is_forgotten_is_not_paid() {
    let (w, _shop, mut wallet) = day_0().await;
    let mut phone = w.wallet("phone").await;
    let sent = Sent::new(&w, "paid", None);
    sent.comes_to(&w, &mut wallet).await;
    read(&mut phone).await;
    by_hand(&w, &mut wallet, &sent.request).await.unwrap();
    let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
    w.clock.advance_ms(MONTH_MS);
    let record = sent.payer_record(&mover);
    mover.run(&[record]);
    w.alice.dispatch().drop_record(&record.0).unwrap();
    assert!(!pays_by_itself(&mut phone, &sent.request).await);
    assert!(by_hand(&w, &mut phone, &sent.request).await.is_err());
    assert_eq!(payments(&w), 1);
    assert!(phone.app().alarm().is_none());
}

/// A payment without a request, which has no date, moved. Whoever still has it, from a backup of
/// before the move too, neither pays it again nor writes its record again.
#[tokio::test]
async fn test_history_moved_payment_without_a_request_stays_moved() {
    let (w, mut shop, mut wallet) = day_0().await;
    let targets = [wallet.app_id()];
    w.list_to_alice(&mut shop, &targets, list_version(1, 1))
        .await;
    read(&mut wallet).await;
    let options = PayOptions::default().with_endpoint(endpoint(REUSABLE));
    let payment = UnrequestedPayment::new(w.bob_id(), btc("0.0015")).with_options(options);
    let paid = wallet.pay_without_request(payment).await.outcome.unwrap();
    let backup = wallet.backup().await.unwrap();
    let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
    let natural = natural_key::payer_payment_record(&w.alice_id(), &paid.attempt_id());
    let record = mover.key(&natural);
    w.clock.advance_ms(MONTH_MS);
    mover.run(&[(record, 0)]);
    for restore in [false, true] {
        if restore {
            wallet = restored(&w, &w.alice, &backup).await;
            read(&mut wallet).await;
            wallet.finish_restore().await.unwrap();
        }
        read(&mut wallet).await;
        wallet.reconcile().await.unwrap();
        idle(&w, &mut wallet).await;
        assert!(!mover.holds(&record));
    }
    assert_eq!(payments(&w), 1);
}

/// Bob's shop gets a certificate for the time that is now, its first one having run out.
pub(super) fn renew_shop(w: &World) {
    let shop = w.bob.identity().app_keys("shop").app_id_bytes();
    let old = w.bob.dispatch().app(&shop).cert.unwrap();
    let scopes = crate::credit_once::selling();
    let renewed = crate::certificate::renew_for(w, &w.bob, "shop", shop, &scopes, DAY_MS);
    crate::certificate::list_for(&w.bob, shop, &old, &renewed);
}
