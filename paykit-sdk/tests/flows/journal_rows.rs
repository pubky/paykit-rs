//! The rows that find the journal's entries (Paykit spec 7.1, 7.2): one beside every entry,
//! named by the claim the entry pays, written and deleted in the entry's own commit. A
//! payment finds the entries of its obligation by them, finished ones included, and a resume
//! the entries it has to look at, so neither reads the wallet's other payments. A row that is
//! damaged, that names an entry the journal doesn't hold, or that is missing where the call
//! can tell is a corrupt store, never "not paid" and never "nothing open".

use std::sync::{Arc, Mutex};

use paykit_lib::AttemptId;
use paykit_sdk::rail::Behaviour;
use paykit_sdk::{PayOptions, PayOutcome, Paykit, PaykitBackup, PaykitConfig, RequestRef};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::error::StoreError;
use pubky_dispatch_client::store::{
    AcquireOutcome, CommitOutcome, KeyValue, MemoryStore, StateStore, StoreOwner, Write, WriteBatch,
};
use pubky_dispatch_core::claims::RECONCILIATION_MS;
use pubky_dispatch_core::enc::b64;
use pubky_dispatch_core::records::DAY_MS;
use serde_json::{json, Value};

use crate::common::{draft, request_from, store, taken_again, FinishRestore, World};
use crate::finish_reconcile::LeftOpen;
use crate::list_reads::{of_family, ReadStore};
use crate::local_state::{corrupt, delete, held, held_json, journal, put, versioned};
use crate::period_payments::{
    by_user, january, monthly, pays_february, period_key, period_record, subscribed_to,
};

/// The row of `attempt`'s entry, by its key and as it stands.
pub(crate) async fn row(wallet: &Paykit, attempt: &AttemptId) -> (String, Value) {
    let entry = held_json(wallet, &journal(attempt)).await;
    let obligation = entry["d"]["obligation"].as_str().unwrap();
    let key = format!("jo/{obligation}/{}", attempt.to_text());
    let row = held_json(wallet, &key).await["d"].clone();
    (key, row)
}

/// The keys of Paykit's state under `prefix`.
async fn keys(wallet: &Paykit, prefix: &str) -> Vec<String> {
    let held = wallet.app().protocol_scan("paykit", prefix.as_bytes());
    let held = held.await.unwrap().into_iter();
    held.map(|(key, _)| String::from_utf8(key).unwrap())
        .collect()
}

/// A new request of bob's, received by alice's wallet.
async fn request(w: &World, wallet: &mut Paykit, shop: &mut Paykit) -> RequestRef {
    let request = request_from(shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    request
}

async fn pay(wallet: &mut Paykit, request: &RequestRef) -> paykit_sdk::Result<PayOutcome> {
    let paid = wallet.pay_request(request, PayOptions::default()).await;
    paid.outcome
}

/// A new request of bob's that alice's wallet pays, the payment method doing `behaviour`.
async fn paid(
    w: &World,
    wallet: &mut Paykit,
    shop: &mut Paykit,
    behaviour: Behaviour,
) -> (RequestRef, AttemptId) {
    let request = request(w, wallet, shop).await;
    w.rail.next(behaviour);
    let outcome = pay(wallet, &request).await.unwrap();
    let open = matches!(outcome, PayOutcome::Pending { .. });
    assert_eq!(open, behaviour == Behaviour::Hang, "{outcome:?}");
    (request, outcome.attempt_id())
}

fn assert_corrupt<T: std::fmt::Debug>(result: paykit_sdk::Result<T>, why: &str) {
    let error = result.expect_err(why);
    assert!(corrupt(&error), "{why}: {error:?}");
}

/// The wallet restored from `backup` on `store`, which holds the installation it replaces for a
/// restore in place, once it left reconcile mode.
async fn restored_on(w: &World, store: Arc<dyn StateStore>, backup: &PaykitBackup) -> Paykit {
    let rail = Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>;
    let env = w.env(&w.alice, store);
    let restored = Paykit::restore(env, PaykitConfig::default(), backup, rail, w.timer());
    Box::pin(restored).await.unwrap()
}

#[tokio::test]
async fn test_journal_rows_a_resume_takes_off_only_what_is_over_with_nothing_to_ask() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let (_, over) = paid(&w, &mut wallet, &mut shop, Behaviour::Succeed).await;
    let (_, failed) = paid(&w, &mut wallet, &mut shop, Behaviour::Fail).await;
    let (_, open) = paid(&w, &mut wallet, &mut shop, Behaviour::Hang).await;
    for attempt in [&over, &failed, &open] {
        assert_eq!(row(&wallet, attempt).await.1, "open");
    }
    // Until a resume went over it a payment that is over stays listed: a call cut off after
    // the payment leaves it so.
    wallet.resume_payments().await.unwrap();
    let entry = held_json(&wallet, &journal(&over)).await;
    let bound = entry["d"]["deadline"].as_u64().unwrap() + RECONCILIATION_MS;
    let taken_off = json!({ "over": { "prune_from_ms": bound } });
    assert_eq!(row(&wallet, &over).await.1, taken_off);
    // The method may still show the failed one paid, and the open one is not over.
    assert_eq!(row(&wallet, &failed).await.1, "open");
    assert_eq!(row(&wallet, &open).await.1, "open");
    // Found made after all, the failed one is reported paid and leaves the list too.
    w.rail.complete_after_failure(&failed);
    w.rail.settle(&open, true);
    let told = wallet.resume_payments().await.unwrap();
    for attempt in [failed, open] {
        let paid = |o: &PayOutcome| matches!(o, PayOutcome::Paid { attempt_id, .. } if *attempt_id == attempt);
        assert!(told.iter().any(paid), "{told:?}");
    }
    assert_ne!(row(&wallet, &open).await.1, "open");
}

#[tokio::test]
async fn test_journal_rows_a_resume_reads_no_entry_taken_off_and_the_notices_once() {
    let w = World::new();
    let reads = Arc::new(ReadStore::default());
    let mut wallet = w.wallet_on("wallet", reads.clone()).await;
    let mut shop = w.shop().await;
    let (_, open) = paid(&w, &mut wallet, &mut shop, Behaviour::Hang).await;
    let mut looked = Vec::new();
    for more in [3, 9] {
        for _ in 0..more {
            paid(&w, &mut wallet, &mut shop, Behaviour::Succeed).await;
        }
        wallet.resume_payments().await.unwrap();
        reads.take();
        wallet.resume_payments().await.unwrap();
        let read = reads.take();
        let others: Vec<_> = read
            .iter()
            .filter(|key| key.starts_with("p/paykit/j/") && !key.ends_with(&open.to_text()))
            .collect();
        assert!(others.is_empty(), "{others:?}");
        assert!(of_family(&read, "j") > 0, "the open payment is read");
        looked.push(["j", "jo", "nt"].map(|family| of_family(&read, family)));
    }
    assert_eq!(looked[0], looked[1]);
}

#[tokio::test]
async fn test_journal_rows_a_payment_reads_only_the_entries_of_its_obligation() {
    let w = World::new();
    let reads = Arc::new(ReadStore::default());
    let mut wallet = w.wallet_on("wallet", reads.clone()).await;
    let mut shop = w.shop().await;
    let (_, other) = paid(&w, &mut wallet, &mut shop, Behaviour::Succeed).await;
    let (again, refused) = paid(&w, &mut wallet, &mut shop, Behaviour::Refuse).await;
    reads.take();
    let second = pay(&mut wallet, &again).await.unwrap();
    assert!(matches!(second, PayOutcome::Paid { .. }), "{second:?}");
    let read = reads.take();
    let of = |key: &str| read.iter().any(|read| read == &format!("p/paykit/{key}"));
    assert!(of(&journal(&refused)), "the earlier attempt of the request");
    assert!(!of(&journal(&other)) && !of("j/"), "{read:?}");
}

/// Alice's wallet, restored on another device, whose payment of January only its finished
/// journal entry shows: the record of that period is gone. Taken off the resume's list.
async fn january_paid_in_the_journal_only(w: &World) -> (Paykit, RequestRef, AttemptId) {
    let mut shop = w.shop().await;
    let mut wallet = w.wallet("wallet").await;
    let (request, _) = subscribed_to(w, &mut shop, &mut wallet, monthly()).await;
    let paid = by_user(&mut wallet, &request, january(), PayOptions::default()).await;
    let paid = paid.unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    pays_february(w, &mut wallet, &request).await;
    let backup = wallet.backup().await.unwrap();
    let record = period_key(&wallet, &request, january());
    drop(wallet);
    w.alice.dispatch().drop_record(&record).unwrap();
    let mut wallet = restored_on(w, store(), &backup).await;
    wallet.receive(None).await.unwrap();
    wallet.finish_restore().await.unwrap();
    wallet.resume_payments().await.unwrap();
    assert!(period_record(w, &wallet, &request, january())
        .await
        .is_none());
    (wallet, request, paid.attempt_id())
}

#[tokio::test]
async fn test_journal_rows_a_finished_payment_is_found_for_its_obligation() {
    // Paykit spec 7.1, No new attempt once paid: only the journal shows January paid, by an
    // entry no resume reads any more.
    let w = World::new();
    let (mut wallet, request, attempt) = january_paid_in_the_journal_only(&w).await;
    let (key, held) = row(&wallet, &attempt).await;
    assert_ne!(held, "open");
    let calls = w.rail.all_pay_calls();
    let again = by_user(&mut wallet, &request, january(), PayOptions::default()).await;
    let error = again.unwrap_err();
    assert_eq!(
        error.refusal(),
        Some(&paykit_sdk::Refusal::AlreadyPaid),
        "{error:?}"
    );
    // It was the entry its row finds: with the entry gone the payment stops at the row.
    let entry = held_json(&wallet, &journal(&attempt)).await;
    delete(&mut wallet, &journal(&attempt)).await;
    let again = by_user(&mut wallet, &request, january(), PayOptions::default()).await;
    assert_corrupt(again, "a row whose entry is gone");
    put(&mut wallet, &journal(&attempt), &entry).await;
    // A damaged row is no "not paid" either.
    let damaged = versioned(&wallet, json!({ "over": { "prune_from_ms": "x" } })).await;
    for damaged in [damaged, versioned(&wallet, json!("paid")).await] {
        put(&mut wallet, &key, &damaged).await;
        let again = by_user(&mut wallet, &request, january(), PayOptions::default()).await;
        assert_corrupt(again, "a damaged row");
    }
    assert_eq!(w.rail.all_pay_calls(), calls);
}

#[tokio::test]
async fn test_journal_rows_damaged_or_dangling_row_stops_a_resume() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let (_, open) = paid(&w, &mut wallet, &mut shop, Behaviour::Hang).await;
    let (key, _) = row(&wallet, &open).await;
    let held = held_json(&wallet, &key).await;
    let entry = held_json(&wallet, &journal(&open)).await;
    let asked = w.rail.lookups_asked(&open);
    let damaged = versioned(&wallet, json!("closed")).await;
    put(&mut wallet, &key, &damaged).await;
    assert_corrupt(wallet.resume_payments().await, "a damaged row");
    put(&mut wallet, &key, &held).await;
    // A row under another claim than the one its entry pays.
    let other = format!("jo/{}/{}", b64(&[7; 32]), open.to_text());
    put(&mut wallet, &other, &held).await;
    assert_corrupt(wallet.resume_payments().await, "another claim's row");
    delete(&mut wallet, &other).await;
    delete(&mut wallet, &journal(&open)).await;
    assert_corrupt(wallet.resume_payments().await, "a row whose entry is gone");
    put(&mut wallet, &journal(&open), &entry).await;
    assert_eq!(w.rail.lookups_asked(&open), asked);
    wallet.resume_payments().await.unwrap();
}

#[tokio::test]
async fn test_journal_rows_missing_row_of_an_attempt_the_claim_lists_stops_its_payment() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let (request, failed) = paid(&w, &mut wallet, &mut shop, Behaviour::Refuse).await;
    let (key, _) = row(&wallet, &failed).await;
    let held = held_json(&wallet, &key).await;
    delete(&mut wallet, &key).await;
    let calls = w.rail.all_pay_calls();
    assert_corrupt(pay(&mut wallet, &request).await, "a missing row");
    assert_eq!(w.rail.all_pay_calls(), calls);
    put(&mut wallet, &key, &held).await;
    let paid = pay(&mut wallet, &request).await.unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
}

#[tokio::test]
async fn test_journal_rows_reconcile_refuses_an_entry_its_row_doesnt_show() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let (_, over) = paid(&w, &mut wallet, &mut shop, Behaviour::Succeed).await;
    let (_, open) = paid(&w, &mut wallet, &mut shop, Behaviour::Hang).await;
    wallet.reconcile().await.unwrap();
    for (attempt, why) in [(over, "a paid one"), (open, "an open one")] {
        let (key, _) = row(&wallet, &attempt).await;
        let held = held_json(&wallet, &key).await;
        delete(&mut wallet, &key).await;
        assert_corrupt(wallet.reconcile().await, why);
        put(&mut wallet, &key, &held).await;
    }
    // An open payment whose row says that nothing is left of it would never be resumed.
    let (key, _) = row(&wallet, &open).await;
    let held = held_json(&wallet, &key).await;
    let off = versioned(&wallet, json!({ "over": { "prune_from_ms": null } })).await;
    put(&mut wallet, &key, &off).await;
    assert_corrupt(wallet.reconcile().await, "an open one taken off");
    put(&mut wallet, &key, &held).await;
    wallet.reconcile().await.unwrap();
}

#[tokio::test]
async fn test_journal_rows_reconcile_refuses_a_row_whose_entry_is_gone() {
    // A resume reads no entry of a payment taken off its list, so it doesn't miss this one:
    // the reconcile, which reads the whole journal, does.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let (_, over) = paid(&w, &mut wallet, &mut shop, Behaviour::Succeed).await;
    paid(&w, &mut wallet, &mut shop, Behaviour::Succeed).await;
    wallet.reconcile().await.unwrap();
    assert_ne!(row(&wallet, &over).await.1, "open");
    let entry = held_json(&wallet, &journal(&over)).await;
    delete(&mut wallet, &journal(&over)).await;
    wallet.resume_payments().await.unwrap();
    assert_corrupt(wallet.reconcile().await, "a row whose entry is gone");
    put(&mut wallet, &journal(&over), &entry).await;
    wallet.reconcile().await.unwrap();
}

/// The bound a row holds, set to `bound`.
async fn set_bound(wallet: &mut Paykit, key: &str, bound: u64) {
    let set = versioned(wallet, json!({ "over": { "prune_from_ms": bound } })).await;
    put(wallet, key, &set).await;
}

#[tokio::test]
async fn test_journal_rows_pruning_goes_by_what_the_entry_says() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let (_, over) = paid(&w, &mut wallet, &mut shop, Behaviour::Succeed).await;
    wallet.resume_payments().await.unwrap();
    let (key, held_row) = row(&wallet, &over).await;
    // A bound the entry doesn't have deletes nothing, and the entry is looked at again.
    set_bound(&mut wallet, &key, 1).await;
    wallet.resume_payments().await.unwrap();
    assert_eq!(row(&wallet, &over).await.1, "open");
    wallet.resume_payments().await.unwrap();
    assert_eq!(row(&wallet, &over).await.1, held_row);
    // Off the list, it goes past its own bound and not before, and its row with it.
    w.clock.advance_ms(DAY_MS + RECONCILIATION_MS - 60_000);
    wallet.receive(None).await.unwrap();
    wallet.resume_payments().await.unwrap();
    assert_eq!(row(&wallet, &over).await.1, held_row);
    w.clock.advance_ms(61_000);
    wallet.receive(None).await.unwrap();
    wallet.resume_payments().await.unwrap();
    assert!(held(&wallet, &journal(&over)).await.is_none());
    assert!(keys(&wallet, "jo/").await.is_empty());
    assert!(wallet.payments().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_journal_rows_an_acknowledged_outcome_goes_with_its_entry_or_after_it() {
    // None is left once both are gone, whichever goes first (Paykit spec 7.2).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    paid(&w, &mut wallet, &mut shop, Behaviour::Succeed).await;
    let (_, later) = paid(&w, &mut wallet, &mut shop, Behaviour::Succeed).await;
    let outcomes = wallet.payment_outcomes().await.unwrap();
    let (last, first): (Vec<_>, Vec<_>) =
        outcomes.iter().partition(|told| told.attempt_id() == later);
    let acknowledged = wallet.acknowledge_payment_outcome(first[0]).await;
    acknowledged.unwrap();
    wallet.resume_payments().await.unwrap();
    assert_eq!(keys(&wallet, "po/").await.len(), 2);
    w.clock.advance_ms(DAY_MS + RECONCILIATION_MS + 1_000);
    wallet.receive(None).await.unwrap();
    wallet.resume_payments().await.unwrap();
    assert!(keys(&wallet, "j/").await.is_empty());
    assert_eq!(
        keys(&wallet, "po/").await,
        [format!("po/{}", later.to_text())]
    );
    wallet.acknowledge_payment_outcome(last[0]).await.unwrap();
    assert!(keys(&wallet, "po/").await.is_empty());
}

/// A restore puts every entry it writes on the list again, those the backup holds and, in
/// place, those only the installation does, whatever row either held.
async fn restore_lists_every_entry(in_place: bool) {
    let w = World::new();
    let installed = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&installed)).await;
    let mut shop = w.shop().await;
    let (_, over) = paid(&w, &mut wallet, &mut shop, Behaviour::Succeed).await;
    let (_, open) = paid(&w, &mut wallet, &mut shop, Behaviour::Hang).await;
    wallet.resume_payments().await.unwrap();
    assert_ne!(row(&wallet, &over).await.1, "open");
    let backup = wallet.backup().await.unwrap();
    let (_, after) = paid(&w, &mut wallet, &mut shop, Behaviour::Succeed).await;
    wallet.resume_payments().await.unwrap();
    drop(wallet);
    let on = if in_place { installed } else { store() };
    let mut wallet = restored_on(&w, on, &backup).await;
    let mut kept = vec![over, open];
    kept.extend(in_place.then_some(after));
    assert_eq!(keys(&wallet, "j/").await.len(), kept.len());
    assert_eq!(keys(&wallet, "jo/").await.len(), kept.len());
    for attempt in &kept {
        assert_eq!(row(&wallet, attempt).await.1, "open");
    }
    // The open payment is resumed from the list.
    w.rail.settle(&open, true);
    wallet.receive(None).await.unwrap();
    wallet.finish_restore().await.unwrap();
    wallet.resume_payments().await.unwrap();
    for attempt in &kept {
        assert_ne!(row(&wallet, attempt).await.1, "open");
    }
}

#[tokio::test]
async fn test_journal_rows_restore_into_a_fresh_store_lists_every_entry() {
    restore_lists_every_entry(false).await;
}

#[tokio::test]
async fn test_journal_rows_restore_in_place_lists_every_entry() {
    restore_lists_every_entry(true).await;
}

/// What the wallet starts from once a reconcile rebuilt the entry of a payment.
#[derive(Clone, Copy, Debug)]
enum Next {
    /// Its own store, loaded again.
    Load,
    /// A restore in place from the backup taken before the payment.
    RestoreOlder,
    /// A restore in place from a backup that holds the rebuilt entry.
    RestoreNewer,
}

#[tokio::test]
async fn test_journal_rows_a_rebuilt_entry_has_its_row_over_a_load_and_a_restore() {
    // A payment made after the backup, which the method shows running, gets its entry back
    // from the reconcile, with its row. A restore in place keeps both before any reconcile
    // could rebuild them again, also from a backup without them. A reconcile, which refuses a
    // row without an entry and an entry without a row, accepts the store whatever the wallet
    // starts from next, before and after the payment ends.
    for next in [Next::Load, Next::RestoreOlder, Next::RestoreNewer] {
        Box::pin(rebuilt_entry_has_its_row(next)).await;
    }
}

async fn rebuilt_entry_has_its_row(next: Next) {
    let w = LeftOpen::of(false, true).world();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    paid(&w, &mut wallet, &mut shop, Behaviour::Succeed).await;
    let older = wallet.backup().await.unwrap();
    let (_, open) = paid(&w, &mut wallet, &mut shop, Behaviour::Hang).await;
    let id = wallet.app_id();
    drop(wallet);

    let storage = store();
    let mut wallet = restored_on(&w, Arc::clone(&storage), &older).await;
    assert_eq!(keys(&wallet, "j/").await.len(), 1, "{next:?}");
    wallet.receive(None).await.unwrap();
    wallet.finish_restore().await.unwrap();
    assert_eq!(row(&wallet, &open).await.1, "open", "{next:?}");
    let newer = wallet.backup().await.unwrap();
    drop(wallet);

    let load = async || {
        let storage = Arc::clone(&storage) as Arc<dyn StateStore>;
        let clock = Arc::clone(&w.clock);
        w.load_on_clock(&w.alice, storage, id, clock).await
    };
    let mut wallet = match next {
        Next::Load => load().await,
        // The store was restored from `older` itself, which would only open it.
        Next::RestoreOlder => restored_on(&w, Arc::clone(&storage), &taken_again(&older)).await,
        Next::RestoreNewer => restored_on(&w, Arc::clone(&storage), &newer).await,
    };
    if !matches!(next, Next::Load) {
        assert!(!wallet.app().already_restored(), "{next:?}");
    }
    assert_eq!(keys(&wallet, "j/").await.len(), 2, "{next:?}");
    assert_eq!(keys(&wallet, "jo/").await.len(), 2, "{next:?}");
    assert_eq!(row(&wallet, &open).await.1, "open", "{next:?}");
    wallet.receive(None).await.unwrap();
    wallet.finish_restore().await.unwrap();
    accepted_by_a_reconcile(&mut wallet, next).await;
    assert_eq!(row(&wallet, &open).await.1, "open", "{next:?}");
    w.rail.settle(&open, true);
    wallet.resume_payments().await.unwrap();
    assert_ne!(row(&wallet, &open).await.1, "open", "{next:?}");
    accepted_by_a_reconcile(&mut wallet, next).await;
    drop(wallet);

    let mut wallet = load().await;
    wallet.receive(None).await.unwrap();
    accepted_by_a_reconcile(&mut wallet, next).await;
    assert_eq!(w.rail.pay_calls(&open), 1, "{next:?}");
}

/// The journal of `wallet` holds its two payments, each with its row, and a reconcile goes.
async fn accepted_by_a_reconcile(wallet: &mut Paykit, next: Next) {
    assert_eq!(keys(wallet, "j/").await.len(), 2, "{next:?}");
    assert_eq!(keys(wallet, "jo/").await.len(), 2, "{next:?}");
    let report = wallet.reconcile().await;
    assert!(report.is_ok(), "{next:?}: {report:?}");
}

#[tokio::test]
async fn test_journal_rows_resume_drops_the_held_notice_of_a_payment_taken_off() {
    // Its entry is on no list: the resume starts from the notice (Paykit spec 3.1, 7.3).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let (_, over) = paid(&w, &mut wallet, &mut shop, Behaviour::Succeed).await;
    wallet.resume_payments().await.unwrap();
    assert_ne!(row(&wallet, &over).await.1, "open");
    // One whose entry is gone is left for the host.
    let gone = AttemptId::generate().unwrap();
    for attempt in [&over, &gone] {
        let notice = json!({
            "kind": "held_without_pay",
            "attempt_id": attempt.to_text(),
            "msg_id": null,
            "counterparty": b64(&w.bob_id()),
            "request_hash": null,
            "raised_at_ms": w.clock.now_ms(),
            "acknowledged": false,
        });
        let notice = versioned(&wallet, notice).await;
        let key = format!("nt/{}/held_without_pay", attempt.to_text());
        put(&mut wallet, &key, &notice).await;
    }
    assert_eq!(wallet.notices().await.unwrap().len(), 2);
    wallet.resume_payments().await.unwrap();
    let left = keys(&wallet, "nt/").await;
    assert_eq!(left, [format!("nt/{}/held_without_pay", gone.to_text())]);
}

/// A store that checks each commit: one that puts a journal entry puts its row as open, and
/// one that deletes an entry deletes its row, so no crash leaves one without the other.
#[derive(Default)]
struct PairedStore {
    inner: MemoryStore,
    /// The commits that wrote an entry, and those that deleted one.
    seen: Mutex<[usize; 2]>,
}

impl PairedStore {
    fn check(&self, batch: &WriteBatch) {
        let text = |key: &[u8]| String::from_utf8_lossy(key).into_owned();
        let entry = |key: &str| key.strip_prefix("p/paykit/j/").map(str::to_owned);
        let (mut put, mut open, mut deleted, mut gone) = (vec![], vec![], vec![], vec![]);
        for write in batch.writes() {
            match write {
                Write::Put { key, value, .. } => {
                    let key = text(key);
                    if key.starts_with("p/paykit/jo/") && value.ends_with(br#""d":"open"}"#) {
                        open.push(key);
                    } else {
                        put.extend(entry(&key));
                    }
                }
                Write::Delete { key, .. } => {
                    let key = text(key);
                    if key.starts_with("p/paykit/jo/") {
                        gone.push(key);
                    } else {
                        deleted.extend(entry(&key));
                    }
                }
                _ => {}
            }
        }
        for (which, (attempts, rows)) in [(put, open), (deleted, gone)].into_iter().enumerate() {
            for attempt in &attempts {
                assert!(
                    rows.iter().any(|row| row.ends_with(attempt.as_str())),
                    "{attempt} without its row"
                );
                self.seen.lock().unwrap()[which] += 1;
            }
        }
    }
}

impl StateStore for PairedStore {
    fn get(&self, ns: &str, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        self.inner.get(ns, key)
    }

    fn scan(
        &self,
        ns: &str,
        prefix: &[u8],
        after: Option<&[u8]>,
        limit: u32,
    ) -> Result<Vec<KeyValue>, StoreError> {
        self.inner.scan(ns, prefix, after, limit)
    }

    fn commit(&self, batch: WriteBatch) -> Result<(), StoreError> {
        self.check(&batch);
        self.inner.commit(batch)
    }

    fn acquire(&self, ns: &str, owner: StoreOwner) -> Result<AcquireOutcome, StoreError> {
        self.inner.acquire(ns, owner)
    }

    fn commit_if(
        &self,
        ns: &str,
        owner: StoreOwner,
        batch: WriteBatch,
    ) -> Result<CommitOutcome, StoreError> {
        self.check(&batch);
        self.inner.commit_if(ns, owner, batch)
    }
}

#[tokio::test]
async fn test_journal_rows_go_with_their_entry_in_every_commit() {
    let w = World::new();
    let paired = Arc::new(PairedStore::default());
    let mut wallet = w.wallet_on("wallet", paired.clone()).await;
    let mut shop = w.shop().await;
    for behaviour in [Behaviour::Succeed, Behaviour::Refuse, Behaviour::Fail] {
        paid(&w, &mut wallet, &mut shop, behaviour).await;
    }
    let (_, open) = paid(&w, &mut wallet, &mut shop, Behaviour::Hang).await;
    w.rail.settle(&open, true);
    wallet.resume_payments().await.unwrap();
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    let mut wallet = restored_on(&w, paired.clone(), &backup).await;
    wallet.receive(None).await.unwrap();
    wallet.finish_restore().await.unwrap();
    w.clock.advance_ms(DAY_MS + RECONCILIATION_MS + 1_000);
    wallet.receive(None).await.unwrap();
    wallet.resume_payments().await.unwrap();
    let [written, deleted] = *paired.seen.lock().unwrap();
    assert!(written > 0 && deleted > 0, "{written} {deleted}");
}
