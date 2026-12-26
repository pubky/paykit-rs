//! The order of a move's writes: whatever step it stops at, and whatever another app writes in
//! between, each record is at the Dispatch or in a file the history record's index names, and
//! nobody pays or credits it twice.

use pubky_dispatch_client::testing::ScriptError;
use pubky_dispatch_core::records::DAY_MS;
use serde_json::Value;

use super::format::Side;
use super::mover::{json, Begun, Dated, Mover, MOVES_AFTER_MS};
use super::{by_hand, day_0, read, Sent};
use crate::common::World;

/// Three requests of day 0 that alice's wallet paid, their records, and an app that may move
/// them now.
async fn three_paid() -> (World, Mover, Vec<Dated>) {
    let (w, _shop, mut wallet) = day_0().await;
    let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
    let mut records = Vec::new();
    for reference in ["one", "two", "three"] {
        let sent = Sent::new(&w, reference, None);
        sent.comes_to(&w, &mut wallet).await;
        by_hand(&w, &mut wallet, &sent.request).await.unwrap();
        records.push(sent.payer_record(&mover));
    }
    w.clock.advance_ms(MOVES_AFTER_MS + DAY_MS);
    (w, mover, records)
}

/// Whether each of `records` is at the Dispatch, or its value of before in a listed file.
fn all_there(mover: &Mover, records: &[(Dated, Value)]) -> bool {
    records
        .iter()
        .all(|((key, _), value)| mover.holds(key) || mover.moved(key).contains(value))
}

fn values(mover: &Mover, records: &[Dated]) -> Vec<(Dated, Value)> {
    let value = |record: &Dated| (*record, json(&mover.value(&record.0).unwrap()));
    records.iter().map(value).collect()
}

pub(super) fn refused(result: Result<(), ScriptError>) -> bool {
    match result {
        Ok(()) => false,
        Err(ScriptError::Refused { .. }) => true,
        Err(other) => panic!("{other:?}"),
    }
}

/// `mover` writes `begun` out and deletes what it may.
fn finish(mover: &Mover, begun: &Begun, records: usize) {
    let root = mover.write(begun);
    let history = mover.point(begun, &root).unwrap();
    for index in 0..records {
        mover.delete(begun, index, history).unwrap();
    }
}

#[tokio::test]
async fn test_history_record_is_listed_before_it_is_deleted() {
    let (_w, mover, records) = three_paid().await;
    let before = values(&mover, &records);
    let begun = mover.begin(&records);
    let file = mover.write_file(&begun);
    assert!(all_there(&mover, &before));
    let root = mover.write_index(&begun, &file);
    // Files that nothing names are no history.
    assert_eq!(mover.root(), None);
    assert!(all_there(&mover, &before));
    let history = mover.point(&begun, &root).unwrap();
    assert_eq!(mover.root(), Some(root));
    for index in 0..records.len() {
        assert!(all_there(&mover, &before));
        mover.delete(&begun, index, history).unwrap();
    }
    assert!(records.iter().all(|(key, _)| !mover.holds(key)));
    assert!(all_there(&mover, &before));
}

/// The service refuses a delete before its own clock allows it, whatever clock the mover has: 30
/// days and 10 minutes after the last write, or after the deadline (Paykit wire 5.11).
#[tokio::test]
async fn test_history_early_delete_is_refused_by_the_service() {
    for paid in [true, false] {
        let (w, _shop, mut wallet) = day_0().await;
        let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
        let until = sent_until(&w);
        let sent = Sent::new(&w, "old", (!paid).then_some(until));
        sent.comes_to(&w, &mut wallet).await;
        w.clock.set_ms(until);
        if paid {
            // Its last write is a day after its date, so that day counts.
            by_hand(&w, &mut wallet, &sent.request).await.unwrap();
        }
        let record = sent.payer_record(&mover);
        let begun = mover.begin(&[record]);
        let root = mover.write(&begun);
        let history = mover.point(&begun, &root).unwrap();
        // The unpaid one could be paid through the last millisecond of its day.
        let due = until + u64::from(!paid) + MOVES_AFTER_MS;
        w.clock.set_ms(due - 1);
        assert!(refused(mover.delete(&begun, 0, history)), "{paid}");
        assert!(mover.holds(&record.0));
        w.clock.set_ms(due);
        mover.delete(&begun, 0, history).unwrap();
        assert!(!mover.holds(&record.0));
    }
}

/// Two apps move at once. The one whose history record comes second is refused, deletes
/// nothing, and goes on from the first one's index.
#[tokio::test]
async fn test_history_second_app_adds_to_the_first_ones_index() {
    let (w, _shop, mut wallet) = day_0().await;
    let one = Mover::join(&w, &w.alice, "one", Side::Payer, &wallet);
    let two = Mover::join(&w, &w.alice, "two", Side::Payer, &wallet);
    let mut records = Vec::new();
    for reference in ["one", "two"] {
        let sent = Sent::new(&w, reference, Some(sent_until(&w)));
        sent.comes_to(&w, &mut wallet).await;
        records.push(sent.payer_record(&one));
    }
    w.clock.advance_ms(MOVES_AFTER_MS + DAY_MS + 1);
    let before = values(&one, &records);
    let (first, second) = (one.begin(&records[..1]), two.begin(&records[1..]));
    let late = two.write(&second);
    let old = two.version(&two.history_key());
    finish(&one, &first, 1);
    assert!(two.point(&second, &late).is_err());
    assert!(refused(two.delete(&second, 0, old)));
    assert!(all_there(&one, &before));
    let again = two.begin(&records[1..]);
    finish(&two, &again, 1);
    assert!(records.iter().all(|(key, _)| !one.holds(key)));
    assert!(all_there(&one, &before));
}

/// A record that changed after its file was written stays, and what is at the Dispatch counts.
#[tokio::test]
async fn test_history_record_that_changed_meanwhile_stays() {
    let (_w, mover, records) = three_paid().await;
    let begun = mover.begin(&records);
    let root = mover.write(&begun);
    let history = mover.point(&begun, &root).unwrap();
    // Any write makes another version; this one is of the same value.
    mover.write_again(&records[1].0);
    mover.delete(&begun, 0, history).unwrap();
    assert!(refused(mover.delete(&begun, 1, history)));
    mover.delete(&begun, 2, history).unwrap();
    let held: Vec<_> = records.iter().map(|(key, _)| mover.holds(key)).collect();
    assert_eq!(held, [false, true, false]);
}

/// Once another app has written the history record, the first one's deletes are refused: its
/// index isn't the one that counts any more.
#[tokio::test]
async fn test_history_delete_waits_for_the_index_that_counts() {
    let (_w, mover, records) = three_paid().await;
    let begun = mover.begin(&records);
    let root = mover.write(&begun);
    let history = mover.point(&begun, &root).unwrap();
    mover.point(&mover.begin(&[]), &root).unwrap();
    assert!(refused(mover.delete(&begun, 0, history)));
    assert!(mover.holds(&records[0].0));
}

/// Wherever a move stops, a wallet that joins long after pays none of its requests again.
#[tokio::test]
async fn test_history_move_that_stopped_anywhere_pays_nothing_twice() {
    // The steps: the file, the index, the history record, and each delete.
    for steps in 0..=6 {
        let (w, _shop, mut wallet) = day_0().await;
        let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
        let mut sent = Vec::new();
        for reference in ["one", "two", "three"] {
            let one = Sent::new(&w, reference, None);
            one.comes_to(&w, &mut wallet).await;
            by_hand(&w, &mut wallet, &one.request).await.unwrap();
            sent.push(one);
        }
        w.clock.advance_ms(MOVES_AFTER_MS + DAY_MS);
        let records: Vec<_> = sent.iter().map(|one| one.payer_record(&mover)).collect();
        let begun = mover.begin(&records);
        if steps >= 1 {
            let file = mover.write_file(&begun);
            if steps >= 2 {
                let root = mover.write_index(&begun, &file);
                if steps >= 3 {
                    let history = mover.point(&begun, &root).unwrap();
                    for index in 0..steps - 3 {
                        mover.delete(&begun, index, history).unwrap();
                    }
                }
            }
        }
        w.clock.advance_ms(400 * DAY_MS);
        super::payer::renew_shop(&w);
        let mut later = w.wallet("later").await;
        read(&mut later).await;
        for one in &sent {
            one.comes_to(&w, &mut later).await;
            let paid = super::pays_by_itself(&mut later, &one.request).await;
            assert!(!paid, "{steps}");
            let again = by_hand(&w, &mut later, &one.request).await;
            assert_eq!(again, Err(paykit_sdk::Refusal::AlreadyPaid), "{steps}");
        }
        assert_eq!(super::payments(&w), 3);
    }
}

fn sent_until(w: &World) -> u64 {
    use pubky_dispatch_client::clock::Clock;
    w.clock.now_ms() + DAY_MS
}
