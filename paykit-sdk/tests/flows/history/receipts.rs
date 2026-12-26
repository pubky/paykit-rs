//! The receipt a payee's app keeps of a payment goes with the copy it lets go of the record, once
//! that moved, unless the receipt alone tells what it is for (Paykit spec 6, "Verified receipts",
//! 6.1).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use paykit_lib::derive::natural_key;
use paykit_lib::records::{ActivityRecord, ActivitySide, RecordedSettlement, StoredMessage};
use paykit_lib::SettlementId;
use paykit_sdk::{read_backup_layer, AppScopes, Paykit};
use pubky_dispatch_client::app::LocalWrite;
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_core::enc::{b64, unb64, unb64_array};
use pubky_dispatch_core::records::DAY_MS;
use serde_json::{json, Value};

use super::format::Side;
use super::losses::paying;
use super::mover::{Dated, Mover, MOVES_AFTER_MS};
use super::payee::{credits, credits_no_more};
use super::payer::restored;
use super::shown::{all, difference};
use super::{day_0, idle, idle_at, read, Folder, NoFolder, MONTH_MS};
use crate::common::{store, FinishRestore, World};
use crate::credit_once::lookup::{self, receipt_in_two_records, TwoRecords};
use crate::credit_once::{
    self, bucket_target, credited_without_a_mark, named, paid_request,
    refused_as_credited_elsewhere, selling,
};
use crate::periods::writes_value;
use crate::provider_loss::{declare_loss, follow_loss};
use crate::receipts::signed_receipt;

const ON: &str = "btc-lightning-bolt11";
const SETTLEMENT: [u8; 32] = [0x61; 32];
const OTHER: [u8; 32] = [0x62; 32];
/// A settlement bucket that no app can read: a mark is longer than that.
const UNREADABLE: &[u8] = br#"{"v":1,"marks":"AA"}"#;

/// Alice pays a request of bob's in `settlement`: bob's record of it, and when it is over.
async fn paid(w: &World, shop: &mut Paykit, wallet: &mut Paykit, settlement: [u8; 32]) -> Dated {
    // Each has a hash of its own.
    w.clock.advance_ms(1_000);
    let over_ms = w.clock.now_ms() + DAY_MS;
    let (_, record) = paid_request(w, shop, wallet, ON, settlement).await;
    (record, over_ms)
}

/// `app` reads that its record at `key` moved, and lets its copy go.
async fn lets_go(w: &World, app: &mut Paykit, key: &[u8; 32]) {
    read(app).await;
    idle(w, app).await;
    assert!(app.app().shared_record(key).await.unwrap().is_none());
}

/// The records of the receipts that a backup of `app` made now has.
async fn in_backup(app: &mut Paykit) -> BTreeSet<[u8; 32]> {
    let bytes = app.backup().await.unwrap().to_bytes().unwrap();
    let backup: Value = serde_json::from_slice(&bytes).unwrap();
    let layer = unb64(backup["layers"][0]["data"].as_str().unwrap()).unwrap();
    let rows = read_backup_layer(&layer).unwrap().into_iter();
    rows.filter(|(key, _)| key.starts_with(b"rc/"))
        .map(|(_, value)| {
            let kept: Value = serde_json::from_slice(&value).unwrap();
            unb64_array(kept["d"]["record"].as_str().unwrap()).unwrap()
        })
        .collect()
}

/// How many rows `app` keeps of receipts: the receipts, those of a settlement, those of a record
/// and those whose settlement isn't named.
async fn rows(app: &Paykit) -> [usize; 4] {
    let mut counts = [0; 4];
    for (count, prefix) in counts.iter_mut().zip(["rc/", "rcs/", "rcr/", "rcu/"]) {
        let rows = app.app().protocol_scan("paykit", prefix.as_bytes()).await;
        *count = rows.unwrap().len();
    }
    counts
}

/// The rows `app` keeps of receipts, to be written to another own app.
async fn kept(app: &Paykit) -> Vec<LocalWrite> {
    let mut kept = Vec::new();
    for prefix in ["rc/", "rcs/", "rcr/"] {
        let rows = app.app().protocol_scan("paykit", prefix.as_bytes()).await;
        kept.extend(rows.unwrap());
    }
    kept.into_iter()
        .map(|(key, value)| LocalWrite::Put { key, value })
        .collect()
}

/// The hashes of the receipts `app` lists.
async fn listed(app: &Paykit) -> BTreeSet<[u8; 32]> {
    let listed = app.retained_payee_receipts().await.unwrap();
    listed.iter().map(|kept| kept.receipt.hash()).collect()
}

/// The receipt goes, in every app of the user and in one restored from a backup that has it, and
/// from their next backups. The apps show it as before. The payment is credited no second time, nor
/// is another in its settlement.
#[tokio::test]
async fn test_history_receipt_goes_with_the_record_that_moved() {
    let (w, mut shop, mut wallet) = day_0().await;
    let mover = Mover::join(&w, &w.bob, "mover", Side::Payee(None), &shop);
    let mut till = w.join(&w.bob, "till", selling()).await;
    let first = paid(&w, &mut shop, &mut wallet, SETTLEMENT).await;
    let receipt = credits(&mut shop, &first.0).await;
    let stays = paid(&w, &mut shop, &mut wallet, OTHER).await;
    credits(&mut shop, &stays.0).await;
    let backup = shop.backup().await.unwrap();
    read(&mut till).await;
    w.clock.advance_ms(MONTH_MS);
    mover.run(&[first]);
    for app in [&mut shop, &mut till] {
        assert_eq!(rows(app).await, [2, 2, 2, 0]);
        let before = all(app, &[]).await;
        assert_eq!(before.own_receipts.len(), 2);
        lets_go(&w, app, &first.0).await;
        assert_eq!(rows(app).await, [1, 1, 1, 0]);
        let changed = difference(&before, &all(app, &[]).await);
        assert!(changed.is_none(), "{}", changed.unwrap());
        assert_eq!(in_backup(app).await, [stays.0].into());
        credits_no_more(app, &first.0, &receipt).await;
    }
    let second = paid(&w, &mut shop, &mut wallet, SETTLEMENT).await;
    refused_as_credited_elsewhere(&mut shop, &second.0).await;
    drop(shop);
    let mut shop = restored(&w, &w.bob, &backup).await;
    assert_eq!(rows(&shop).await, [2, 2, 2, 0]);
    read(&mut shop).await;
    shop.finish_restore().await.unwrap();
    lets_go(&w, &mut shop, &first.0).await;
    assert_eq!(rows(&shop).await, [1, 1, 1, 0]);
    refused_as_credited_elsewhere(&mut shop, &second.0).await;
}

/// Alice's service is lost after her shop's record moved and before the shop lets its copy go,
/// whether or not it was `told` of the delete there. At the new service her till wrote the bucket
/// first, and the shop can't read it, so it can't write its marks into it either. The mark it
/// remembers is enough to let the receipt go, and nothing else in that settlement is credited.
#[tokio::test]
async fn test_history_receipt_goes_by_a_mark_remembered_from_before_a_loss() {
    for told in [false, true] {
        let w = World::new();
        let mut shop = w.join(&w.alice, "shop", selling()).await;
        // It is off until the loss, and has seen nothing of the payment.
        let mut till = w.join(&w.alice, "till", selling()).await;
        let mut wallet = w.join(&w.bob, "wallet", paying()).await;
        shop.app_mut().invite(&w.bob_id()).await.unwrap();
        wallet.app_mut().invite(&w.alice_id()).await.unwrap();
        let mut mover = Mover::join(&w, &w.alice, "mover", Side::Payee(None), &shop);
        let first = paid(&w, &mut shop, &mut wallet, SETTLEMENT).await;
        credits(&mut shop, &first.0).await;
        w.clock.advance_ms(MONTH_MS);
        mover.run(&[first]);
        if told {
            read(&mut shop).await;
        }
        let kept = shop.app().shared_record(&first.0).await.unwrap().unwrap();
        assert_eq!(kept.deleted, told);
        let next = declare_loss(&w);
        mover.goes_on_at(Arc::clone(&next), w.clock.now_ms());
        follow_loss(&mut till).await;
        let bucket = bucket_target(&w, &shop, SETTLEMENT);
        writes_value(&mut till, &bucket, UNREADABLE).await;
        follow_loss(&mut shop).await;
        let bucket = shop.app().record_key(&bucket).unwrap();
        let held = shop.app().shared_record(&bucket).await.unwrap().unwrap();
        assert_eq!(held.content.value(), Some(UNREADABLE), "{told}");
        assert_eq!(mover.holds(&first.0), !told);
        if !told {
            // The shop brought its copy, so the record moves again.
            w.clock.advance_ms(2 * MOVES_AFTER_MS);
            mover.run(&[first]);
        }
        assert_eq!(rows(&shop).await, [1, 1, 1, 0], "{told}");
        lets_go(&w, &mut shop, &first.0).await;
        assert_eq!(rows(&shop).await, [0; 4], "{told}");
        let second = paid(&w, &mut shop, &mut wallet, SETTLEMENT).await;
        refused_as_credited_elsewhere(&mut shop, &second.0).await;
    }
}

/// The records of the phone's own request and of one that the seller's server sent under its label
/// moved, and the phone read them. Its backup has neither receipt. The phone is lost, in the second
/// round with the provider. While the Homeserver doesn't answer, a new phone says that some are
/// missing, shows neither payment as unpaid, and credits no other in their settlements. Then it
/// shows both as before: status, place, details and receipt. After the provider loss it learns of
/// the label, and so of the server's payment, once the server is at the new service.
#[tokio::test]
async fn test_history_receipts_a_backup_left_out_come_back_from_the_files() {
    for is_lost in [false, true] {
        let w = World::new();
        let mut phone = w.join(&w.alice, "phone", selling()).await;
        let label = paykit_lib::Label::parse("shop1").unwrap();
        let sells = AppScopes::new().request_label(&label).build().unwrap();
        let mut server = w.join(&w.alice, "server", sells).await;
        let mut wallet = w.join(&w.bob, "wallet", paying()).await;
        for app in [&mut phone, &mut server] {
            app.app_mut().invite(&w.bob_id()).await.unwrap();
        }
        wallet.app_mut().invite(&w.alice_id()).await.unwrap();
        let own = paid(&w, &mut phone, &mut wallet, SETTLEMENT).await;
        credits(&mut phone, &own.0).await;
        let order = paid(&w, &mut server, &mut wallet, OTHER).await;
        credits(&mut server, &order.0).await;
        read(&mut phone).await;
        w.clock.advance_ms(MONTH_MS);
        let label = Side::Payee(Some(label));
        Mover::join(&w, &w.alice, "mover", Side::Payee(None), &phone).run(&[own]);
        Mover::join(&w, &w.alice, "second mover", label, &server).run(&[order]);
        let before = all(&phone, &[]).await;
        assert_eq!(before.own_receipts.len(), 2);
        for record in [own.0, order.0] {
            lets_go(&w, &mut phone, &record).await;
        }
        assert_eq!(rows(&phone).await, [0; 4]);
        assert_eq!(in_backup(&mut phone).await, BTreeSet::new());
        let backup = phone.backup().await.unwrap();
        drop(phone);
        if is_lost {
            declare_loss(&w);
        }

        let mut phone = restored(&w, &w.alice, &backup).await;
        if is_lost {
            follow_loss(&mut phone).await;
        }
        let away = NoFolder::of(&w);
        away.says(Folder::Away);
        idle_at(&*away, &mut phone).await;
        let now = all(&phone, &[]).await;
        assert!(now.payee_activity.is_empty(), "{is_lost}");
        assert!(now.own_receipts.is_empty(), "{is_lost}");
        assert_eq!(now.payee_activity.left_out, 0, "{is_lost}");
        assert!(now.payee_activity.not_loaded > 0, "{is_lost}");
        idle(&w, &mut phone).await;
        if is_lost {
            let now = all(&phone, &[]).await;
            let shown: Vec<_> = now.payee_activity.iter().map(|one| one.record).collect();
            assert_eq!(shown, [own.0]);
            let counts = (now.payee_activity.left_out, now.payee_activity.not_loaded);
            assert_eq!(counts, (0, 0), "nothing here names the label yet");
            follow_loss(&mut server).await;
            read(&mut phone).await;
            idle(&w, &mut phone).await;
        }
        let changed = difference(&before, &all(&phone, &[]).await);
        assert!(changed.is_none(), "{is_lost}: {}", changed.unwrap());

        let mut phone = restored(&w, &w.alice, &backup).await;
        if is_lost {
            follow_loss(&mut phone).await;
        }
        for settlement in [SETTLEMENT, OTHER] {
            let second = paid(&w, &mut phone, &mut wallet, settlement).await;
            refused_as_credited_elsewhere(&mut phone, &second.0).await;
        }
    }
}

/// A till never held a payment's record, but a backup left it the receipt. The record's only file
/// has the payment without the receipt, or a rejection that names another label than the record's,
/// so that no app goes by it. The receipt stays then, as the only one there is.
#[tokio::test]
async fn test_history_receipt_that_no_file_has_stays() {
    for (is_filed, reads) in [(true, true), (false, true), (true, false)] {
        let (w, mut shop, mut wallet) = day_0().await;
        let mover = Mover::join(&w, &w.bob, "mover", Side::Payee(None), &shop);
        let over_ms = w.clock.now_ms() + DAY_MS;
        let (request, record) = paid_request(&w, &mut shop, &mut wallet, ON, SETTLEMENT).await;
        credits(&mut shop, &record).await;
        let kept = kept(&shop).await;
        if !is_filed || !reads {
            let held = mover.value(&record).unwrap();
            let mut value = ActivityRecord::read(&held, &w.bob_id(), ActivitySide::Payee).unwrap();
            if !is_filed {
                value.receipt = None;
                value.settlement = None;
            }
            if !reads {
                let (kind, refs) = (
                    "paykit.payment_request_rejection",
                    vec![request.request_hash],
                );
                let body = json!({ "label": "shop1" }).as_object().unwrap().clone();
                let rejection = w.sign_as(&w.alice, "wallet", &w.bob, kind, refs, body);
                let (cert, at_ms) = (wallet.app().cert().signed(), Some(w.clock.now_ms()));
                let stored = StoredMessage::new(w.alice_id(), cert, rejection, at_ms, &w.bob_id());
                value.response = Some(stored.unwrap());
            }
            let natural = natural_key::request_record(&request.payee, &request.request_hash);
            let target = Side::Payee(None).record(&natural);
            mover.overwrite(&target, &value.to_json().unwrap());
        }
        w.clock.advance_ms(MONTH_MS);
        mover.run(&[(record, over_ms)]);
        let mut till = w.join(&w.bob, "till", selling()).await;
        read(&mut till).await;
        let app = till.app_mut();
        app.protocol_commit("paykit", &kept).await.unwrap();
        idle(&w, &mut till).await;
        let filed = till.app().filed_record("paykit.payee_activity", &record);
        assert_eq!(filed.await.unwrap().len(), 1);
        let goes = is_filed && reads;
        let expected = if goes { [0; 4] } else { [1, 1, 1, 0] };
        assert_eq!(rows(&till).await, expected, "{is_filed} {reads}");
        assert_eq!(till.retained_payee_receipts().await.unwrap().len(), 1);
    }
}

/// Another record has the same receipt under another settlement, so a credit of that one finds the
/// receipt too. It stays when its own record moves, and the other settlement credits nothing. So it
/// does in an app restored after the other record moved. Where the device still has a copy of that
/// record, only that says that this settlement finds the receipt. On a new device only the backup
/// does, and on one that let the copy go and takes an earlier backup, only what the device keeps.
#[tokio::test]
async fn test_history_receipt_that_another_settlement_finds_stays() {
    let [with_copy, new, earlier] = ["the same device", "a new device", "an earlier backup"];
    for restored_on in [None, Some(with_copy), Some(new), Some(earlier)] {
        let TwoRecords {
            w,
            mut wallet,
            shop,
            mut till,
            device,
            early,
            genuine,
            copied,
        } = receipt_in_two_records().await;
        let mover = Mover::join(&w, &w.bob, "mover", Side::Payee(None), &shop);
        if let Some(on) = restored_on {
            w.clock.advance_ms(MONTH_MS);
            mover.run(&[(copied, 0)]);
            read(&mut till).await;
            if on != with_copy {
                lets_go(&w, &mut till, &copied).await;
            }
            let backup = till.backup().await.unwrap();
            drop(till);
            let device = if on == new { store() } else { device };
            let backup = if on == earlier { early } else { backup };
            till = lookup::restored(&w, &device, &backup).await;
        }
        assert_eq!(rows(&till).await, [1, 2, 1, 0], "{restored_on:?}");
        w.clock.advance_ms(MONTH_MS);
        mover.run(&[(genuine, 0)]);
        lets_go(&w, &mut till, &genuine).await;
        assert_eq!(rows(&till).await, [1, 2, 1, 0], "{restored_on:?}");
        let second = paid(&w, &mut till, &mut wallet, credit_once::OTHER).await;
        refused_as_credited_elsewhere(&mut till, &second.0).await;
        let kept = till.retained_payee_receipts().await.unwrap();
        assert!(kept.iter().any(|kept| kept.record == genuine));
    }
}

/// Two files have the record, each with a receipt of its own. A till that held the record with the
/// first receipt keeps that one. One that has only a receipt left, whichever of the two and
/// whichever file it reads first, lists both.
#[tokio::test]
async fn test_history_receipts_of_two_files_are_both_shown() {
    let (w, mut shop, mut wallet) = day_0().await;
    let mover = Mover::join(&w, &w.bob, "mover", Side::Payee(None), &shop);
    let (request, record) = paid_request(&w, &mut shop, &mut wallet, ON, SETTLEMENT).await;
    credits(&mut shop, &record).await;
    let mut holds_first = w.join(&w.bob, "first till", selling()).await;
    read(&mut holds_first).await;
    let held = mover.value(&record).unwrap();
    let mut value = ActivityRecord::read(&held, &w.bob_id(), ActivitySide::Payee).unwrap();
    w.clock.advance_ms(MONTH_MS);
    mover.run(&[(record, 0)]);

    let first = value.receipt.take().unwrap().hash();
    let proof = value.proof.clone().unwrap();
    let receipt = signed_receipt(&w, &shop, &request, &proof);
    let both = BTreeSet::from([first, receipt.hash()]);
    assert_eq!(both.len(), 2);
    value.receipt = Some(receipt);
    let natural = natural_key::request_record(&request.payee, &request.request_hash);
    let target = Side::Payee(None).record(&natural);
    mover.overwrite(&target, &value.to_json().unwrap());
    let mut holds_second = w.join(&w.bob, "second till", selling()).await;
    read(&mut holds_second).await;
    let kept = [kept(&holds_first).await, kept(&holds_second).await];
    w.clock.advance_ms(MONTH_MS);
    mover.run(&[(record, 0)]);
    assert_eq!(mover.moved(&record).len(), 2);

    lets_go(&w, &mut holds_first, &record).await;
    assert_eq!(rows(&holds_first).await, [1, 1, 1, 0]);
    assert_eq!(listed(&holds_first).await, both);
    for (n, kept) in kept.iter().enumerate() {
        let mut till = w.join(&w.bob, &format!("till {n}"), selling()).await;
        read(&mut till).await;
        let app = till.app_mut();
        app.protocol_commit("paykit", kept).await.unwrap();
        assert_eq!(listed(&till).await.len(), 1);
        idle(&w, &mut till).await;
        assert_eq!(listed(&till).await, both, "{n}");
    }
}

/// Credited by hand without a mark: the receipt alone says that the settlement is credited.
#[tokio::test]
async fn test_history_receipt_without_a_mark_stays_and_refuses_a_second_credit() {
    let (w, mut shop, mut wallet) = day_0().await;
    let mover = Mover::join(&w, &w.bob, "mover", Side::Payee(None), &shop);
    let first = paid(&w, &mut shop, &mut wallet, SETTLEMENT).await;
    credited_without_a_mark(&w.bob, &mut shop, &first.0).await;
    w.clock.advance_ms(MONTH_MS);
    mover.run(&[first]);
    lets_go(&w, &mut shop, &first.0).await;
    assert_eq!(rows(&shop).await, [1, 1, 1, 0]);
    let second = paid(&w, &mut shop, &mut wallet, SETTLEMENT).await;
    refused_as_credited_elsewhere(&mut shop, &second.0).await;
}

/// The till's payment method couldn't name the settlement when the till took the receipt, so the
/// till can't tell yet whether the receipt is for another one too.
#[tokio::test]
async fn test_history_receipt_whose_settlement_is_not_named_stays() {
    let (w, mut shop, mut wallet) = day_0().await;
    let mover = Mover::join(&w, &w.bob, "mover", Side::Payee(None), &shop);
    let mut till = w.join(&w.bob, "till", selling()).await;
    let first = paid(&w, &mut shop, &mut wallet, SETTLEMENT).await;
    credits(&mut shop, &first.0).await;
    w.rail.settlement_not_now_on(ON, true);
    read(&mut till).await;
    w.rail.settlement_not_now_on(ON, false);
    w.clock.advance_ms(MONTH_MS);
    mover.run(&[first]);
    lets_go(&w, &mut till, &first.0).await;
    assert_eq!(rows(&till).await, [1, 1, 1, 1]);
}

/// Another own app recorded a settlement that the proof isn't of. The one recorded has no mark, so
/// the till's receipt alone refuses it.
#[tokio::test]
async fn test_history_receipt_of_two_settlements_stays_and_refuses_both() {
    let (w, mut shop, mut wallet) = day_0().await;
    let mover = Mover::join(&w, &w.bob, "mover", Side::Payee(None), &shop);
    let over_ms = w.clock.now_ms() + DAY_MS;
    let (request, record) = paid_request(&w, &mut shop, &mut wallet, ON, SETTLEMENT).await;
    credits(&mut shop, &record).await;
    let mut value = ActivityRecord::read(
        &mover.value(&record).unwrap(),
        &w.bob_id(),
        ActivitySide::Payee,
    )
    .unwrap();
    let other = SettlementId::new(named(&w, OTHER)).unwrap();
    value.settlement = Some(RecordedSettlement::Named(other));
    let natural = natural_key::request_record(&request.payee, &request.request_hash);
    mover.overwrite(
        &Side::Payee(None).record(&natural),
        &value.to_json().unwrap(),
    );
    let mut till = w.join(&w.bob, "till", selling()).await;
    read(&mut till).await;
    w.clock.advance_ms(MONTH_MS);
    mover.run(&[(record, over_ms)]);
    lets_go(&w, &mut till, &record).await;
    assert_eq!(rows(&till).await, [1, 2, 1, 0]);
    for settlement in [SETTLEMENT, OTHER] {
        let second = paid(&w, &mut till, &mut wallet, settlement).await;
        refused_as_credited_elsewhere(&mut till, &second.0).await;
    }
}

/// A record the shop keeps two receipts of keeps both.
#[tokio::test]
async fn test_history_receipts_of_a_record_with_two_stay() {
    let (w, mut shop, mut wallet) = day_0().await;
    let mover = Mover::join(&w, &w.bob, "mover", Side::Payee(None), &shop);
    let first = paid(&w, &mut shop, &mut wallet, SETTLEMENT).await;
    credits(&mut shop, &first.0).await;
    let second = paid(&w, &mut shop, &mut wallet, OTHER).await;
    credits(&mut shop, &second.0).await;
    let found = shop.app().protocol_scan("paykit", b"rcr/").await.unwrap();
    let mut found: BTreeMap<_, _> = found
        .into_iter()
        .map(|(key, row)| (key, serde_json::from_slice::<Value>(&row).unwrap()))
        .collect();
    let hashes = found.values().flat_map(|row| {
        let hashes = row["d"]["receipts"].as_str().unwrap();
        unb64(hashes).unwrap()
    });
    let both = b64(&hashes.collect::<Vec<_>>());
    let key = format!("rcr/{}", b64(&first.0)).into_bytes();
    let mut row = found.remove(&key).unwrap();
    row["d"]["receipts"] = both.into();
    let value = serde_json::to_vec(&row).unwrap();
    let write = [LocalWrite::Put { key, value }];
    let app = shop.app_mut();
    app.protocol_commit("paykit", &write).await.unwrap();
    w.clock.advance_ms(MONTH_MS);
    mover.run(&[first]);
    lets_go(&w, &mut shop, &first.0).await;
    assert_eq!(rows(&shop).await, [2, 2, 2, 0]);
}
