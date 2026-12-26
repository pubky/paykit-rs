//! What an app reads at the Homeserver before its user acts, and what it does with a file (Paykit
//! spec 6.1, "Not here", "Joining" and "Automatic payments").

use std::sync::Arc;

use paykit_lib::records::{ActivityRecord, ActivitySide};
use paykit_sdk::{HistoryWork, PayOptions, Refusal, RequestStatus};
use pubky_dispatch_client::clock::Clock;

use super::format::{Kind, Name, Side};
use super::mover::{json, Mover};
use super::payer::a_year_on;
use super::{
    by_hand, by_hand_over, day_0, doubt, idle, payments, pays_by_itself, read, works, Folder,
    NoFolder, Sent, MONTH_MS,
};
use crate::common::{inject_value_sealed_at, World};
use crate::divergent::confirm;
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
    let mut later = a_year_on(&w, &sent).await;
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

/// The same for the mark, a cancellation and a rejection, where the user's phone brought another
/// copy of the record, which conflicts with the tablet's at one version. Only a read shows that.
/// Nothing from the file is written over it until the user confirmed the record (Paykit spec 6,
/// "Divergent records"). A stop in the file refuses the payment all the same.
#[tokio::test]
async fn test_history_loss_file_joins_no_record_with_a_conflicting_upload() {
    for stop in [None, Some(Refusal::Cancelled), Some(Refusal::Rejected)] {
        let (w, _shop, mut wallet) = day_0().await;
        let mut tablet = w.wallet("tablet").await;
        let sent = Sent::new(&w, "changed", None);
        sent.comes_to(&w, &mut wallet).await;
        read(&mut tablet).await;
        let mut mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
        let record = sent.payer_record(&mover);
        match &stop {
            None => changed(&w, &mover, &sent, |record| record.manual_only = true),
            Some(stop) => {
                let by_payee = *stop == Refusal::Cancelled;
                sent.stop(&w, &mut wallet, by_payee).await;
            }
        }
        w.clock.advance_ms(MONTH_MS);
        mover.run(&[record]);
        let phone = wallet.app_id();
        drop(wallet);
        let next = declare_loss(&w);
        mover.goes_on_at(Arc::clone(&next), w.clock.now_ms());
        follow_loss(&mut tablet).await;
        // The tablet finds the file's index, and then the phone brings its copy.
        idle(&w, &mut tablet).await;
        next.make_divergent(phone, record.0, [7; 32]).unwrap();
        let version = || next.record(&record.0).unwrap().state.version;
        let before = version();

        // The user pays over the doubt of the loss, which isn't the one of the record.
        let seen = by_hand(&w, &mut tablet, &sent.request).await;
        let refused = match seen {
            Err(Refusal::MayBePaid { .. }) => {
                let options = PayOptions::default().with_may_be_paid_confirmed(doubt(seen));
                by_hand_over(&*w.homeserver, &mut tablet, &sent.request, options).await
            }
            other => other,
        };
        match &stop {
            None => assert!(
                matches!(refused, Err(Refusal::Divergent { .. })),
                "{refused:?}"
            ),
            Some(stop) => assert_eq!(refused.as_ref(), Err(stop)),
        }
        idle(&w, &mut tablet).await;
        assert_eq!(version(), before, "{stop:?}");
        let held = tablet.app().shared_record(&record.0).await.unwrap();
        assert!(held.unwrap().divergent, "{stop:?}");

        confirm(&mut tablet, &record.0).await.unwrap();
        idle(&w, &mut tablet).await;
        assert!(version() > before, "{stop:?}");
        let held = mover.value(&record.0).unwrap();
        let held = ActivityRecord::read(&held, &w.alice_id(), ActivitySide::Payer).unwrap();
        let joined = match &stop {
            None => held.manual_only,
            Some(Refusal::Cancelled) => held.cancellation.is_some(),
            Some(_) => held.response.is_some(),
        };
        assert!(joined, "{stop:?}");
        assert_eq!(payments(&w), 0);
    }
}

/// The record that a request opened again in the place of a moved one takes what the file has. Not
/// so where another own app wrote it since and this wallet refuses that write, which may hold what
/// the wallet never sees: it writes nothing over it by itself.
#[tokio::test]
async fn test_history_file_joins_no_record_under_a_refused_write() {
    for is_refused in [false, true] {
        let (w, _shop, mut wallet) = day_0().await;
        let sent = Sent::new(&w, "paid", None);
        sent.comes_to(&w, &mut wallet).await;
        by_hand(&w, &mut wallet, &sent.request).await.unwrap();
        let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
        let record = sent.payer_record(&mover);
        w.clock.advance_ms(MONTH_MS);
        mover.run(&[record]);
        let mut later = a_year_on(&w, &sent).await;
        let opened = mover.value(&record.0).unwrap();
        if is_refused {
            let mut tablet = w.wallet("tablet").await;
            let at = Side::Payer.record(&sent.natural_key());
            inject_value_sealed_at(&w.alice, "tablet", &mut tablet, &at, &opened, &[7; 32]).await;
            read(&mut later).await;
        }
        let held = later.app().shared_record(&record.0).await.unwrap().unwrap();
        assert_eq!(held.flagged, is_refused);
        let version = || w.alice.dispatch().record(&record.0).unwrap().state.version;
        let before = version();
        for work in [HistoryWork::before(sent.request, None), HistoryWork::idle()] {
            works(&*w.homeserver, &mut later, work).await;
        }
        assert_eq!(version() == before, is_refused);
        let shown = later.request(&sent.request).await.unwrap();
        assert_eq!(shown.status, RequestStatus::Paid);
        assert_eq!(payments(&w), 1);
    }
}

/// What a history file holds at a record's key that is no record of it.
const NO_RECORD: &[u8] = br#"{"v":1}"#;

/// A request paid and moved is in two files, and one has something else at its key. The proof in
/// the other one counts all the same, in whichever order the index has them (Paykit spec 6.1,
/// "Joining").
#[tokio::test]
async fn test_history_file_without_a_record_hides_no_proof_of_another() {
    for proof_first in [true, false] {
        let (w, _shop, mut wallet) = day_0().await;
        let sent = Sent::new(&w, "paid", None);
        sent.comes_to(&w, &mut wallet).await;
        by_hand(&w, &mut wallet, &sent.request).await.unwrap();
        let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
        let record = sent.payer_record(&mover);
        let paid = mover.value(&record.0).unwrap();
        let mut values = [&paid, NO_RECORD];
        if !proof_first {
            values.reverse();
        }
        for value in values {
            mover.overwrite(&Side::Payer.record(&sent.natural_key()), value);
            w.clock.advance_ms(MONTH_MS);
            mover.run(&[record]);
        }
        assert_eq!(mover.moved(&record.0).len(), 2);
        let mut later = a_year_on(&w, &sent).await;
        let again = by_hand(&w, &mut later, &sent.request).await;
        assert_eq!(again, Err(Refusal::AlreadyPaid), "{proof_first}");
        // The wallet still knows it once the files are gone.
        let root = mover.root().unwrap();
        for file in mover.files_of(&root, &record.0) {
            mover.lose(Kind::Records, &file);
        }
        let again = by_hand(&w, &mut later, &sent.request).await;
        assert_eq!(again, Err(Refusal::AlreadyPaid), "{proof_first}");
        assert_eq!(payments(&w), 1);
    }
}

/// The record of `sent` moves with each of `values`, one after the other: the file of each.
fn in_files(w: &World, mover: &Mover, sent: &Sent, values: &[Vec<u8>]) -> Vec<Name> {
    let record = sent.payer_record(mover);
    let mut files = Vec::new();
    for value in values {
        mover.overwrite(&Side::Payer.record(&sent.natural_key()), value);
        w.clock.advance_ms(MONTH_MS);
        mover.run(&[record]);
        let listed = mover.files_of(&mover.root().unwrap(), &record.0);
        files.extend(listed.into_iter().find(|file| !files.contains(file)));
    }
    files
}

/// A paid request is in two files, one of them from before the payment, and the later wallet gets
/// only one: the other is lost, or doesn't come now. The proof counts where it is in the one that
/// came. Where that one shows none, it may be in the other, so the doubt stays (Paykit spec 6.1,
/// "Not here" and "Joining").
#[tokio::test]
async fn test_history_file_counts_for_what_it_shows_beside_one_that_doesnt_come() {
    for (paid_comes, is_lost) in [(true, true), (true, false), (false, true), (false, false)] {
        let (w, _shop, mut wallet) = day_0().await;
        let sent = Sent::new(&w, "paid", None);
        sent.comes_to(&w, &mut wallet).await;
        let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
        let record = sent.payer_record(&mover);
        let unpaid = mover.value(&record.0).unwrap();
        by_hand(&w, &mut wallet, &sent.request).await.unwrap();
        let paid = mover.value(&record.0).unwrap();
        let mut values = [paid, unpaid];
        if !paid_comes {
            values.reverse();
        }
        let files = in_files(&w, &mover, &sent, &values);
        let own = NoFolder::of(&w);
        own.says(Folder::There);
        if is_lost {
            mover.lose(Kind::Records, &files[1]);
        } else {
            own.holds_back(Side::Payer.path(Kind::Records, &files[1]));
        }
        let mut later = a_year_on(&w, &sent).await;
        let options = PayOptions::default();
        let again = by_hand_over(&*own, &mut later, &sent.request, options).await;
        if paid_comes {
            assert_eq!(again, Err(Refusal::AlreadyPaid), "{is_lost}");
        } else {
            assert!(doubt(again).may_be_moved, "{is_lost}");
            assert!(!pays_by_itself(&mut later, &sent.request).await);
        }
        assert_eq!(payments(&w), 1);
        // One that didn't come is asked for again.
        *own.held_back.lock().unwrap() = None;
        let options = PayOptions::default();
        let again = by_hand_over(&*own, &mut later, &sent.request, options).await;
        if paid_comes || !is_lost {
            assert_eq!(again, Err(Refusal::AlreadyPaid), "{is_lost}");
        } else {
            assert!(doubt(again).may_be_moved);
        }
        assert_eq!(payments(&w), 1);
    }
}

/// A request its payee cancelled, or its payer rejected, is in two files, and the one from before
/// that is lost. The stop in the other refuses the payment, although the wallet can't tell what
/// else there was (Paykit spec 6.1, "Not here").
#[tokio::test]
async fn test_history_stop_in_a_file_counts_beside_one_that_is_lost() {
    for (by_payee, refusal) in [(true, Refusal::Cancelled), (false, Refusal::Rejected)] {
        let (w, _shop, mut wallet) = day_0().await;
        let sent = Sent::new(&w, "stopped", None);
        sent.comes_to(&w, &mut wallet).await;
        let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
        let value = || mover.value(&sent.payer_record(&mover).0).unwrap();
        let open = value();
        sent.stop(&w, &mut wallet, by_payee).await;
        let files = in_files(&w, &mover, &sent, &[value(), open]);
        assert_eq!(files.len(), 2);
        mover.lose(Kind::Records, &files[1]);
        let mut later = a_year_on(&w, &sent).await;
        let refused = by_hand(&w, &mut later, &sent.request).await;
        assert_eq!(refused, Err(refusal));
        assert_eq!(payments(&w), 0);
    }
}
