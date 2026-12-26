//! Which records an app moves: those of a payment that was made, on the payee's side of one
//! credited, whose date and last write are 30 days and 10 minutes back, oldest first and a full file
//! at a time (Paykit spec 6.1).

mod payer;
mod periods;

use std::collections::BTreeSet;
use std::future::{poll_fn, Future};
use std::pin::pin;
use std::sync::{Arc, Mutex};
use std::task::Poll;

use paykit_lib::bodies::RequestDestination;
use paykit_lib::collections::Collection;
use paykit_lib::derive::{
    mark_settlement_tag, natural_key, occurrence_tag, settlement_bucket, settlement_tag,
};
use paykit_lib::records::{
    ActivityRecord, ActivitySide, OccurrenceKind, SettlementMark, MAX_SETTLEMENT_MARKS,
};
use paykit_lib::{PaymentEndpointPayload, PaymentReference, SettlementId};
use paykit_sdk::rail::Behaviour;
use paykit_sdk::{
    HistoryWork, PayOptions, PayOutcome, Paykit, PaykitConfig, ReceiptDetails, RequestDraft,
    RequestRef, UnrequestedPayment,
};
use pubky_dispatch_client::app::{FileFill, OpBatch, RecordTarget, UserConfirmed};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::error::StoreError;
use pubky_dispatch_client::store::{
    AcquireOutcome, CommitOutcome, KeyValue, MemoryStore, StateStore, StoreOwner, WriteBatch,
};
use pubky_dispatch_client::testing::{Fault, ScriptedDispatch};
use pubky_dispatch_core::enc::b64;
use pubky_dispatch_core::message::MessagePlaintext;
use pubky_dispatch_core::records::DAY_MS;
use serde_json::Value;

use super::format::Side;
use super::losses::{comes_after_the_loss, follows_unlisted, joins, paying};
use super::mover::{json, Mover, MOVES_AFTER_MS};
use super::payee::{credits, credits_no_more};
use super::payer::restored;
use super::shown::all;
use super::{day_0, idle, read, works};
use crate::common::{
    btc, draft, endpoint, list_version, request_from, store, FinishRestore, World,
};
use crate::credit_once::{paid_request, payee_target, selling};
use crate::divergent::{confirm_refused, edit_held, set_divergent};
use crate::period_payments::monthly;
use crate::periods::writes_value;
use crate::provider_loss::{declare_loss, follow_loss};

/// More requests than one file holds, each as long as [`long`] makes it.
const FULL: usize = 30;

/// `draft` with a note so long that few such requests fill a file.
fn long(draft: RequestDraft) -> RequestDraft {
    let note = serde_json::json!({ "note": "n".repeat(12_000) });
    draft.with_metadata(note.as_object().unwrap().clone())
}

/// A request that can be paid at any time.
fn undated() -> RequestDraft {
    let invoice = PaymentEndpointPayload::new("lnbc1invoice").unwrap();
    let endpoints = [(endpoint("btc-lightning-bolt11"), invoice)];
    let to = RequestDestination::Endpoints(endpoints.into());
    RequestDraft::new(btc("1"), PaymentReference::new("undated").unwrap(), to)
}

/// Bob's shop sends alice's `wallet` a long request like `draft`: it and the shop's record.
async fn requested(
    w: &World,
    shop: &mut Paykit,
    wallet: &mut Paykit,
    draft: RequestDraft,
) -> (RequestRef, [u8; 32]) {
    // Each is later than the one before, so it moves after it.
    w.clock.advance_ms(1_000);
    let request = request_from(shop, wallet.identity(), long(draft)).await;
    read(wallet).await;
    let shown = shop.payee_activity().await.unwrap();
    let mut shown = shown.iter();
    let shown = shown.find(|one| one.request_hash == Some(request.request_hash));
    (request, shown.unwrap().record)
}

/// The wallet pays `request` by hand, and the shop reads the proof.
async fn pays(shop: &mut Paykit, wallet: &mut Paykit, request: &RequestRef) {
    let options = PayOptions::default();
    let paid = wallet.pay_request(request, options).await.outcome.unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    read(shop).await;
}

/// [`FULL`] requests from now on, each paid and credited, so that what is finished and older than
/// them moves with them: the shop's records of them.
async fn fill(w: &World, shop: &mut Paykit, wallet: &mut Paykit) -> Vec<[u8; 32]> {
    let mut records = Vec::new();
    for _ in 0..FULL {
        let sent = draft("1", w.clock.now_ms());
        records.push(credited(w, shop, wallet, sent).await.1);
    }
    records
}

/// Requests from now on, each paid and credited, until the last one makes a file of the records of
/// `side` full: all records of it, the oldest first.
async fn fill_with_the_last(
    w: &World,
    shop: &mut Paykit,
    wallet: &mut Paykit,
    side: Collection,
) -> Vec<[u8; 32]> {
    for _ in 0..FULL {
        let sent = draft("1", w.clock.now_ms());
        credited(w, shop, wallet, sent).await;
        // The receipt is in its record too.
        read(wallet).await;
        let app = match side {
            Collection::PayerActivity => wallet.app(),
            _ => shop.app(),
        };
        let mut held = app.records_of(side.name()).await.unwrap();
        held.sort_by_key(|held| held.written_at_ms);
        let mut file = FileFill::default();
        if held.iter().any(|held| file.add(held)) {
            return held.iter().map(|held| held.key).collect();
        }
    }
    panic!("no file is full")
}

/// [`requested`], paid by the wallet and credited by the shop.
async fn credited(
    w: &World,
    shop: &mut Paykit,
    wallet: &mut Paykit,
    draft: RequestDraft,
) -> (RequestRef, [u8; 32]) {
    let (request, record) = requested(w, shop, wallet, draft).await;
    pays(shop, wallet, &request).await;
    credits(shop, &record).await;
    (request, record)
}

fn live(dispatch: &ScriptedDispatch, key: &[u8; 32]) -> bool {
    dispatch
        .record(key)
        .is_some_and(|record| !record.state.deleted)
}

fn live_each(dispatch: &ScriptedDispatch, keys: &[[u8; 32]]) -> Vec<bool> {
    keys.iter().map(|key| live(dispatch, key)).collect()
}

/// A store that notes which records an app opens.
#[derive(Default)]
struct Opened {
    inner: MemoryStore,
    keys: Mutex<Vec<Vec<u8>>>,
}

impl Opened {
    /// How often one of `records` was opened since the last call.
    fn take(&self, records: &[[u8; 32]]) -> usize {
        let records: Vec<_> = records
            .iter()
            .map(|key| format!("rec/{}", b64(key)))
            .collect();
        let opened = std::mem::take(&mut *self.keys.lock().unwrap());
        let is_one = |key: &&Vec<u8>| records.iter().any(|record| record.as_bytes() == **key);
        opened.iter().filter(is_one).count()
    }
}

impl StateStore for Opened {
    fn get(&self, ns: &str, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        self.keys.lock().unwrap().push(key.to_vec());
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
        self.inner.commit_if(ns, owner, batch)
    }
}

/// By their sizes the records fill a file, but half of them can't move. Idle work judges them once:
/// with nothing new the next one opens none of them and asks nobody. Once there are others, all
/// are judged again, and a file moves.
#[tokio::test]
async fn test_history_idle_work_judges_nothing_again_until_something_is_new() {
    for payers in [true, false] {
        // Another app pays, so that the wallet holds none of the claims.
        let (w, mut shop, mut tablet) = day_0().await;
        let opened = Arc::new(Opened::default());
        let kept: Arc<dyn StateStore> = opened.clone();
        let mut wallet = w.wallet_on("phone", Arc::clone(&kept)).await;
        if !payers {
            shop = till_on(&w, &kept).await;
        }
        let collection = match payers {
            true => Collection::PayerActivity.name(),
            false => Collection::PayeeActivity.name(),
        };
        fill(&w, &mut shop, &mut tablet).await;
        w.clock.advance_ms(MOVES_AFTER_MS + DAY_MS);
        let app = if payers { &mut wallet } else { &mut shop };
        read(app).await;
        let held = app.app().records_of(collection).await.unwrap();
        let keys: Vec<_> = held.iter().map(|held| held.key).collect();
        assert_eq!(keys.len(), FULL);
        let in_doubt = &keys[..FULL / 2];
        for key in in_doubt {
            set_divergent(&kept, app, key, true);
        }
        let mut idle_work = Vec::new();
        for _ in 0..3 {
            let before = w.router.log().len();
            opened.take(&[]);
            works(&*w.homeserver, app, HistoryWork::idle()).await;
            // The client opens those in doubt for itself.
            let judged = opened.take(&keys[FULL / 2..]);
            idle_work.push((judged, w.router.log().len() - before));
        }
        assert!(idle_work[0].0 >= FULL / 2, "{idle_work:?}");
        assert_eq!(idle_work[0].1 >= FULL / 2, payers, "{idle_work:?}");
        assert_eq!(idle_work[1..], [(0, 0); 2]);
        // The shop credits nothing while one of its records is in doubt.
        for key in in_doubt {
            set_divergent(&kept, app, key, false);
        }
        fill(&w, &mut shop, &mut tablet).await;
        w.clock.advance_ms(MOVES_AFTER_MS + DAY_MS);
        let (app, dispatch) = match payers {
            true => (&mut wallet, w.alice.dispatch()),
            false => (&mut shop, w.bob.dispatch()),
        };
        for key in in_doubt {
            set_divergent(&kept, app, key, true);
        }
        idle(&w, app).await;
        let stays = live_each(dispatch, &keys);
        assert!(stays[..FULL / 2].iter().all(|live| *live), "{stays:?}");
        assert!(stays[FULL / 2..].iter().all(|live| !live), "{stays:?}");
    }
}

/// A full file that couldn't be written is tried again, though no other record is due since.
#[tokio::test]
async fn test_history_full_file_is_tried_again_with_nothing_new() {
    let (w, mut shop, mut wallet) = day_0().await;
    let keys = fill_with_the_last(&w, &mut shop, &mut wallet, Collection::PayeeActivity).await;
    w.clock.advance_ms(MOVES_AFTER_MS + DAY_MS);
    w.homeserver.fail_writes(1, false);
    for moved in [false, true] {
        idle(&w, &mut shop).await;
        assert_eq!(!live(w.bob.dispatch(), &keys[0]), moved);
    }
}

/// A record that its deadline keeps is judged again a month after it, though no other is due since.
/// It makes the file full, and being the last to finish it isn't in it itself.
#[tokio::test]
async fn test_history_record_kept_by_its_deadline_is_judged_again_after_it() {
    let (w, mut shop, mut wallet) = day_0().await;
    let until_ms = w.clock.now_ms() + 60 * DAY_MS;
    let asked = undated().with_payment_deadline_ms(until_ms);
    let (_, record) = credited(&w, &mut shop, &mut wallet, asked).await;
    let keys = fill_with_the_last(&w, &mut shop, &mut wallet, Collection::PayeeActivity).await;
    assert_eq!(keys[0], record);
    let others = keys.len() - 1;
    for (at_ms, moved) in [
        (until_ms - DAY_MS, false),
        (until_ms + MOVES_AFTER_MS + DAY_MS, true),
    ] {
        w.clock.set_ms(at_ms);
        idle(&w, &mut shop).await;
        let stays = live_each(w.bob.dispatch(), &keys);
        assert_eq!(stays, [vec![true], vec![!moved; others]].concat());
    }
}

/// Records that can't move hold back no other, though they are the oldest: one seen divergent, one
/// that fits no file, one whose last write nothing dates and one in doubt. The payer's and the
/// payee's alike.
#[tokio::test]
async fn test_history_records_that_cant_move_hold_back_no_other() {
    for payers in [true, false] {
        let (w, mut shop, _) = day_0().await;
        let kept = store();
        let mut wallet = w.wallet_on("phone", Arc::clone(&kept)).await;
        if !payers {
            shop = till_on(&w, &kept).await;
        }
        let mut front = Vec::new();
        for _ in 0..4 {
            let sent = draft("1", w.clock.now_ms());
            let (request, payees) = credited(&w, &mut shop, &mut wallet, sent).await;
            front.push(match payers {
                true => payer::record_of(&wallet, &request),
                false => payees,
            });
        }
        fill(&w, &mut shop, &mut wallet).await;
        w.clock.advance_ms(MOVES_AFTER_MS + DAY_MS);
        let (moving, collection, dispatch) = match payers {
            true => (&mut wallet, Collection::PayerActivity, w.alice.dispatch()),
            false => (&mut shop, Collection::PayeeActivity, w.bob.dispatch()),
        };
        read(moving).await;
        let held = moving.app().records_of(collection.name()).await.unwrap();
        let behind = held.iter().map(|held| held.key);
        let behind: Vec<_> = behind.filter(|key| !front.contains(key)).collect();
        let long = "n".repeat(262_100);
        let long = serde_json::json!({ "note": long, "proof": {}, "receipt": {} });
        set_divergent(&kept, moving, &front[0], true);
        edit_held(&kept, &moving.app_id(), &front[1], |row| {
            row["content"]["Value"] = format!(":{long}").into();
        });
        edit_held(&kept, &moving.app_id(), &front[2], |row| {
            row["written_at_ms"] = Value::Null;
        });
        edit_held(&kept, &moving.app_id(), &front[3], |row| {
            row["doubtful"] = true.into();
        });
        works(&*w.homeserver, moving, HistoryWork::idle()).await;
        assert_eq!(live_each(dispatch, &front), [true; 4], "{payers}");
        assert!(live_each(dispatch, &behind).contains(&false), "{payers}");
    }
}

/// Of the payee's requests only one that is credited with its mark goes, however old the others are.
#[tokio::test]
async fn test_history_payee_moves_credited_payments_alone() {
    let (w, mut shop, mut wallet) = day_0().await;
    let mut requests = Vec::new();
    let mut records = Vec::new();
    let now = w.clock.now_ms();
    for kind in 0..8 {
        let sent = match kind {
            0..=3 => draft("1", now),
            7 => monthly(),
            // These have no deadline.
            _ => undated(),
        };
        let (request, record) = requested(&w, &mut shop, &mut wallet, sent).await;
        requests.push(request);
        records.push(record);
    }
    // 0: credited with its mark. 1: a proof nobody credited.
    pays(&mut shop, &mut wallet, &requests[0]).await;
    credits(&mut shop, &records[0]).await;
    pays(&mut shop, &mut wallet, &requests[1]).await;
    // 2: credited by hand while the settlement's mark can't be written.
    pays(&mut shop, &mut wallet, &requests[2]).await;
    w.bob.dispatch().fail_next(Fault::Error {
        path: "/ops".into(),
        code: pubky_dispatch_core::http::ErrorCode::TooLarge,
        current: Value::Null,
    });
    let unmarked = ReceiptDetails::new().with_unmarked_credit_confirmed(UserConfirmed::new());
    let credit = shop.confirm_payment_with(&records[2], unmarked).await;
    assert!(credit.unwrap().is_some());
    // Nobody pays the others. 3: expires. 4: rejected. 5: cancelled. 6: can still be paid. 7:
    // recurring, and nobody accepts it.
    wallet.reject_request(&requests[4], None).await.unwrap();
    shop.cancel_sent_request(&records[5], None).await.unwrap();
    read(&mut shop).await;
    fill(&w, &mut shop, &mut wallet).await;
    w.clock.advance_ms(MOVES_AFTER_MS + DAY_MS);
    read(&mut shop).await;
    idle(&w, &mut shop).await;
    let mut stays = [true; 8];
    stays[0] = false;
    assert_eq!(live_each(w.bob.dispatch(), &records), stays);
}

/// Nothing goes before both its date and its last write are old enough, by the service's time.
#[tokio::test]
async fn test_history_nothing_moves_before_its_last_write_is_old() {
    let (w, mut shop, mut wallet) = day_0().await;
    let mut records = Vec::new();
    for _ in 0..FULL {
        let sent = draft("1", w.clock.now_ms());
        let (request, record) = requested(&w, &mut shop, &mut wallet, sent).await;
        pays(&mut shop, &mut wallet, &request).await;
        records.push(record);
    }
    // The credit comes five days after the date.
    w.clock.advance_ms(5 * DAY_MS);
    for record in &records {
        credits(&mut shop, record).await;
    }
    for (more_ms, moved) in [(MOVES_AFTER_MS - 1_000, false), (1_000, true)] {
        w.clock.advance_ms(more_ms);
        read(&mut shop).await;
        idle(&w, &mut shop).await;
        let gone = live_each(w.bob.dispatch(), &records).contains(&false);
        assert_eq!(gone, moved);
    }
}

/// The shop is stopped after any number of the steps of a move and restored from a backup of that
/// moment, while the till moves too.
#[tokio::test]
async fn test_history_move_stopped_anywhere_credits_nothing_again() {
    let mut ended = false;
    let mut steps = 0;
    while !ended {
        let (w, mut shop, mut wallet) = day_0().await;
        let mut till = w.join(&w.bob, "till", selling()).await;
        let records = all_credited(&w, &mut shop, &mut wallet).await;
        w.clock.advance_ms(MOVES_AFTER_MS + DAY_MS);
        read(&mut till).await;
        read(&mut shop).await;
        let mut work = HistoryWork::idle();
        for _ in 0..steps {
            ended = !step(&w, &mut shop, &mut work).await;
        }
        let backup = shop.backup().await.unwrap();
        idle(&w, &mut till).await;
        drop(shop);
        let mut shop = restored(&w, &w.bob, &backup).await;
        read(&mut shop).await;
        shop.finish_restore().await.unwrap();
        idle(&w, &mut shop).await;
        credits_nothing_again(&w, [shop, till], &records).await;
        steps += 1;
    }
}

/// Drop what the device of `app` keeps of the history files, as if it had kept none.
fn forget_files(device: &Arc<dyn StateStore>, app: &Paykit) {
    let ns = pubky_dispatch_client::store::client_namespace(&app.app_id());
    let mut batch = WriteBatch::new();
    for prefix in ["histr/", "histf/"] {
        batch.delete_prefix(&ns, prefix).unwrap();
    }
    device.commit(batch).unwrap();
}

/// A till moves records of which its device keeps no file, as after a run that was dropped midway.
/// Their receipts stay until it has read the file again. They are listed as before all the time.
#[tokio::test]
async fn test_history_receipts_stay_while_the_device_keeps_no_file() {
    let (w, _, mut wallet) = day_0().await;
    let device = store();
    let mut till = till_on(&w, &device).await;
    let records = all_credited(&w, &mut till, &mut wallet).await;
    w.clock.advance_ms(MOVES_AFTER_MS + DAY_MS);
    read(&mut till).await;
    let listed = all(&till, &[]).await.own_receipts;
    assert_eq!(listed.len(), records.len());
    let mut work = HistoryWork::idle();
    loop {
        forget_files(&device, &till);
        let step = till.next_history_step(&mut work).await.unwrap().unwrap();
        // The step that deleted the first records would read their file again.
        let is_live = |one: &Credited| live(w.bob.dispatch(), &one.record);
        if !records.iter().all(is_live) {
            break;
        }
        let answer = step.run(&*w.homeserver).await;
        till.finish_history_step(&mut work, answer).await.unwrap();
    }
    drop(work);
    for stay in [true, false] {
        let kept = till.app().protocol_scan("paykit", b"rc/").await.unwrap();
        assert_eq!(kept.len() == records.len(), stay, "{}", kept.len());
        assert_eq!(all(&till, &[]).await.own_receipts, listed);
        idle(&w, &mut till).await;
    }
}

/// Two shops move the same records at once, step by step in turns.
#[tokio::test]
async fn test_history_two_apps_that_move_at_once_credit_nothing_again() {
    let (w, mut shop, mut wallet) = day_0().await;
    let mut till = w.join(&w.bob, "till", selling()).await;
    let records = all_credited(&w, &mut shop, &mut wallet).await;
    w.clock.advance_ms(MOVES_AFTER_MS + DAY_MS);
    read(&mut till).await;
    read(&mut shop).await;
    let mut both = [HistoryWork::idle(), HistoryWork::idle()];
    let mut moving = true;
    while moving {
        moving = false;
        for (app, work) in [&mut shop, &mut till].into_iter().zip(&mut both) {
            moving |= step(&w, app, work).await;
        }
    }
    credits_nothing_again(&w, [shop, till], &records).await;
}

/// The payee's record of a request that is paid and credited.
struct Credited {
    record: [u8; 32],
    value: Value,
    proof: MessagePlaintext,
    receipt: String,
}

/// [`FULL`] of them.
async fn all_credited(w: &World, shop: &mut Paykit, wallet: &mut Paykit) -> Vec<Credited> {
    let mut records = Vec::new();
    for _ in 0..FULL {
        let (request, record) = requested(w, shop, wallet, draft("1", w.clock.now_ms())).await;
        pays(shop, wallet, &request).await;
        let receipt = credits(shop, &record).await;
        let held = shop.app().shared_record(&record).await.unwrap().unwrap();
        let value = held.content.value().unwrap();
        let activity = ActivityRecord::read(value, &shop.identity(), ActivitySide::Payee).unwrap();
        records.push(Credited {
            record,
            value: json(value),
            proof: activity.proof.unwrap().plaintext().clone(),
            receipt,
        });
    }
    records
}

/// One step of `work`; `false` when it has none left.
async fn step(w: &World, app: &mut Paykit, work: &mut HistoryWork) -> bool {
    let Some(step) = app.next_history_step(work).await.unwrap() else {
        return false;
    };
    let answer = step.run(&*w.homeserver).await;
    app.finish_history_step(work, answer).await.unwrap();
    true
}

/// Some of `records` moved, and each is at the Dispatch or whole in a file the index names. Their
/// proofs come once more to `apps` and to one that joins now: none credits a payment again, and none
/// takes a shared record for forged.
async fn credits_nothing_again(w: &World, apps: [Paykit; 2], records: &[Credited]) {
    let reader = Mover::join(w, &w.bob, "reader", Side::Payee(None), &apps[0]);
    let mut moved = records.iter().filter(|one| !reader.holds(&one.record));
    assert!(moved.clone().next().is_some());
    assert!(moved.all(|one| reader.moved(&one.record).contains(&one.value)));
    let later = w.join(&w.bob, "later", selling()).await;
    for mut app in apps.into_iter().chain([later]) {
        for one in records {
            w.deliver(&w.alice, "wallet", &w.bob, &[app.app_id()], &one.proof);
        }
        idle(w, &mut app).await;
        for one in records {
            credits_no_more(&mut app, &one.record, &one.receipt).await;
        }
        assert!(app.app().alarm().is_none());
    }
}

/// `app`, which moves nothing itself, read that some of `records` were moved: it keeps its copies
/// and shows no own app as faulty. Returns how many moved.
async fn names_nobody(app: &Paykit, records: &[[u8; 32]]) -> usize {
    let mut moved = 0;
    for record in records {
        let copy = app.app().shared_record(record).await.unwrap().unwrap();
        assert!(copy.content.value().is_some(), "{copy:?}");
        assert!(!copy.flagged && !copy.not_taken, "{copy:?}");
        moved += usize::from(copy.deleted);
    }
    assert!(app.app().flagged_writes().await.unwrap().is_empty());
    assert_eq!(app.app().alarm(), None);
    moved
}

/// A till that moves nothing itself takes the shop's deletes as an own app's work.
#[tokio::test]
async fn test_history_till_that_moves_nothing_flags_no_delete() {
    let (w, mut shop, mut wallet) = day_0().await;
    let mut till = w.join(&w.bob, "till", selling()).await;
    let records = fill(&w, &mut shop, &mut wallet).await;
    read(&mut till).await;
    assert_eq!(names_nobody(&till, &records).await, 0);
    w.clock.advance_ms(MOVES_AFTER_MS + DAY_MS);
    idle(&w, &mut shop).await;
    read(&mut till).await;
    assert!(names_nobody(&till, &records).await > 1);
}

/// A payment made at once waits for the request's deadline all the same: until then an app takes a
/// request that isn't here as one that never moved.
#[tokio::test]
async fn test_history_credited_request_moves_a_month_after_its_deadline() {
    let (w, mut shop, mut wallet) = day_0().await;
    let until_ms = w.clock.now_ms() + 60 * DAY_MS;
    let asked = undated().with_payment_deadline_ms(until_ms);
    let (_, record) = credited(&w, &mut shop, &mut wallet, asked).await;
    fill(&w, &mut shop, &mut wallet).await;
    // The second time is late enough for what the first one adds.
    for (at_ms, moved) in [
        (until_ms + MOVES_AFTER_MS - DAY_MS, false),
        (until_ms + 2 * MOVES_AFTER_MS + DAY_MS, true),
    ] {
        w.clock.set_ms(at_ms);
        idle(&w, &mut shop).await;
        assert_eq!(!live(w.bob.dispatch(), &record), moved);
        fill(&w, &mut shop, &mut wallet).await;
    }
}

/// Records that don't fill a file stay where they are.
#[tokio::test]
async fn test_history_records_that_fill_no_file_stay() {
    let (w, mut shop, mut wallet) = day_0().await;
    let sent = draft("1", w.clock.now_ms());
    let (_, record) = credited(&w, &mut shop, &mut wallet, sent).await;
    w.clock.advance_ms(MOVES_AFTER_MS + DAY_MS);
    read(&mut shop).await;
    idle(&w, &mut shop).await;
    assert!(live(w.bob.dispatch(), &record));
}

/// Finished payments of one label move into the label's own folder, whether the shop approved for it
/// moves them or an own app that sells without a label. Those without one move into the payee's.
#[tokio::test]
async fn test_history_payments_move_into_the_folder_of_their_label() {
    let of_the_label = "/priv/paykit/v1/payee/labels/ours/history/";
    for (seller, mover, folder) in [
        (0, 0, "/priv/paykit/v1/payee/history/"),
        (1, 1, of_the_label),
        (1, 0, of_the_label),
    ] {
        let (w, shop, mut wallet) = day_0().await;
        let mut apps = [shop, w.labelled_shop("till", "ours").await];
        let sent = draft("1", w.clock.now_ms());
        let (_, record) = credited(&w, &mut apps[seller], &mut wallet, sent).await;
        fill(&w, &mut apps[seller], &mut wallet).await;
        w.clock.advance_ms(MOVES_AFTER_MS + DAY_MS);
        idle(&w, &mut apps[mover]).await;
        assert!(!live(w.bob.dispatch(), &record), "{seller} {mover}");
        let written = w.homeserver.paths(&w.bob_id(), "/priv/");
        assert!(!written.is_empty(), "{seller} {mover}");
        for path in written {
            assert!(path.starts_with(folder), "{path}");
        }
    }
}

/// The record that holds the mark of `settlement`.
fn bucket_of(shop: &Paykit, settlement: &SettlementId) -> RecordTarget {
    let tag = settlement_tag(shop.app().naming_key(), settlement.as_bytes());
    let bucket = natural_key::settlement_bucket(settlement_bucket(&tag));
    payee_target(Collection::Settlements, &bucket)
}

/// `shop` writes the bucket of `settlement` anew, with `marks` alone.
async fn writes_marks(shop: &mut Paykit, settlement: &SettlementId, marks: &[SettlementMark]) {
    let bucket = bucket_of(shop, settlement);
    let marks: Vec<u8> = marks.iter().flat_map(SettlementMark::to_bytes).collect();
    let value = serde_json::json!({ "v": 1, "marks": b64(&marks) });
    let value = serde_json::to_vec(&value).unwrap();
    let put = shop.app_mut().record_op(&bucket, Some(&value), Vec::new());
    let put = OpBatch::for_protocol("paykit").entry(put.await.unwrap());
    shop.app_mut().submit_batch(put).await.unwrap();
}

/// The shop's record at `key`.
async fn activity_at(shop: &Paykit, key: &[u8; 32]) -> ActivityRecord {
    let held = shop.app().shared_record(key).await.unwrap().unwrap();
    let value = held.content.value().unwrap();
    ActivityRecord::read(value, &shop.identity(), ActivitySide::Payee).unwrap()
}

/// A credited payment stays while its settlement's bucket at the Dispatch doesn't mark it as
/// credited to that payment, though the shop remembers the mark: once the record is gone, the bucket
/// alone tells the other own apps.
#[tokio::test]
async fn test_history_payment_waits_for_its_mark_at_the_dispatch() {
    for elsewhere in [false, true] {
        let (w, mut shop, mut wallet) = day_0().await;
        let sent = draft("1", w.clock.now_ms());
        let (_, record) = credited(&w, &mut shop, &mut wallet, sent).await;
        let others = fill(&w, &mut shop, &mut wallet).await;
        let payment = activity_at(&shop, &record).await;
        let settlement = payment.settlement.as_ref().unwrap().id().unwrap();
        let tag = settlement_tag(shop.app().naming_key(), settlement.as_bytes());
        let ours = mark_settlement_tag(&tag);
        let mark = |settlement| SettlementMark {
            settlement,
            kind: OccurrenceKind::OneTimeRequest.code(),
            occurrence: [0; 8],
            day: 0,
        };
        // A write of the bucket without the mark, as after a provider loss: it is full of other
        // settlements, so the shop can't add its mark again, or it marks this one as credited to
        // another occurrence.
        let marks: Vec<_> = if elsewhere {
            vec![mark(ours)]
        } else {
            (0..MAX_SETTLEMENT_MARKS as u64)
                .map(|n| {
                    let mut settlement = [0; 12];
                    settlement[4..].copy_from_slice(&n.to_be_bytes());
                    mark(settlement)
                })
                .collect()
        };
        writes_marks(&mut shop, settlement, &marks).await;
        w.clock.advance_ms(MOVES_AFTER_MS + DAY_MS);
        idle(&w, &mut shop).await;
        assert!(live_each(w.bob.dispatch(), &others).contains(&false));
        assert!(live(w.bob.dispatch(), &record), "{elsewhere}");
    }
}

/// The keys of the settlement buckets with the marks of `records`.
async fn buckets_of(shop: &Paykit, records: &[Credited]) -> BTreeSet<[u8; 32]> {
    let mut buckets = BTreeSet::new();
    for one in records {
        let payment = activity_at(shop, &one.record).await;
        let bucket = bucket_of(shop, payment.settlement.as_ref().unwrap().id().unwrap());
        buckets.insert(shop.app().record_key(&bucket).unwrap());
    }
    buckets
}

/// Alice's Dispatch is lost, and her `till` brings what it holds to the new one, but for `buckets`.
async fn lost_with_the_buckets(
    w: &World,
    till: &mut Paykit,
    buckets: &BTreeSet<[u8; 32]>,
) -> Arc<ScriptedDispatch> {
    let next = declare_loss(w);
    follow_loss(till).await;
    for bucket in buckets {
        next.drop_record(bucket).unwrap();
    }
    next
}

/// Alice's Dispatch was lost, and her till brought her payments to the new one, but not the buckets
/// with their marks. The shop still holds a copy of each bucket, and yet its payments stay, before
/// it knows that the buckets are missing and after. They move once another own app brought the
/// buckets back, and an app that joins then finds the marks there: it credits neither a payment that
/// moved nor another one paid in the same settlement.
#[tokio::test]
async fn test_history_loss_payment_waits_until_its_mark_is_back() {
    const SETTLEMENT: [u8; 32] = [0x51; 32];
    let w = World::new();
    let mut shop = w.join(&w.alice, "shop", selling()).await;
    let mut till = w.join(&w.alice, "till", selling()).await;
    let mut phone = w.join(&w.alice, "phone", selling()).await;
    let mut wallet = w.join(&w.bob, "wallet", paying()).await;
    wallet.app_mut().invite(&w.alice_id()).await.unwrap();
    w.rail.next(Behaviour::InSettlement(SETTLEMENT));
    let records = all_credited(&w, &mut shop, &mut wallet).await;
    read(&mut till).await;
    read(&mut phone).await;
    let buckets = buckets_of(&shop, &records).await;
    let next = lost_with_the_buckets(&w, &mut till, &buckets).await;
    w.clock.advance_ms(MOVES_AFTER_MS + DAY_MS);
    follows_unlisted(&next, &mut shop).await;
    // It has read the payments there, but doesn't know yet that the buckets are missing.
    for one in &records {
        let payment = activity_at(&shop, &one.record).await;
        let natural = payment.natural_key(&shop.identity()).unwrap();
        let target = Side::Payee(None).record(&natural);
        shop.app_mut().read_record(&target).await.unwrap();
    }
    works(&*w.homeserver, &mut shop, HistoryWork::idle()).await;
    assert!(records.iter().all(|one| live(&next, &one.record)));
    follow_loss(&mut shop).await;
    idle(&w, &mut shop).await;
    for bucket in &buckets {
        let copy = shop.app().shared_record(bucket).await.unwrap().unwrap();
        assert!(copy.content.value().is_some() && !live(&next, bucket));
    }
    assert!(records.iter().all(|one| live(&next, &one.record)));

    follow_loss(&mut phone).await;
    assert!(buckets.iter().all(|bucket| live(&next, bucket)));
    idle(&w, &mut phone).await;
    assert!(!live(&next, &records[0].record));

    let mut later = joins(&w, &next, "later", selling()).await;
    let first = &records[0];
    comes_after_the_loss(&w, &next, "wallet", &mut later, &first.proof).await;
    credits_no_more(&mut later, &first.record, &first.receipt).await;
    let (_, again) = paid_request(
        &w,
        &mut later,
        &mut wallet,
        "btc-lightning-bolt11",
        SETTLEMENT,
    )
    .await;
    let credit = later.confirm_payment(&again).await;
    assert!(matches!(credit, Ok(None)), "{credit:?}");
}

/// The shop had found a full file of credited payments when alice's Dispatch was lost, and her till
/// brought them to the new one without the buckets with their marks. The shop goes on with the same
/// idle work before it has listed what the new one has: it judges each payment again, and moves
/// none. The same where the host dropped a step while it handed what was found to the client.
#[tokio::test]
async fn test_history_loss_payments_are_judged_again() {
    let judging = payments_judged_before_a_loss_stay(None).await;
    payments_judged_before_a_loss_stay(Some(judging)).await;
}

/// The loss comes after as many steps, or where the client was handed what they found. Returns how
/// many steps came before that.
async fn payments_judged_before_a_loss_stay(steps: Option<usize>) -> usize {
    let w = World::new();
    let opened = Arc::new(Opened::default());
    let config = PaykitConfig::default();
    let mut shop = w
        .join_with(&w.alice, "shop", selling(), config, opened.clone())
        .await;
    let mut till = w.join(&w.alice, "till", selling()).await;
    let mut wallet = w.join(&w.bob, "wallet", paying()).await;
    wallet.app_mut().invite(&w.alice_id()).await.unwrap();
    let records = all_credited(&w, &mut shop, &mut wallet).await;
    read(&mut till).await;
    let buckets = buckets_of(&shop, &records).await;
    w.clock.advance_ms(MOVES_AFTER_MS + DAY_MS);
    read(&mut shop).await;
    let mut work = HistoryWork::idle();
    let mut before = 0;
    if let Some(steps) = steps {
        while before < steps {
            assert!(step(&w, &mut shop, &mut work).await);
            before += 1;
        }
    } else {
        // The client reads this first of a run, before it notes which histories that is for.
        let payees = shop.app().collection_id(Collection::PayeeActivity.name());
        let first = format!("rcare/{}", b64(&payees));
        opened.take(&[]);
        while !dropped_after(&opened, first.as_bytes(), &mut shop, &mut work).await {
            before += 1;
        }
    }

    let next = lost_with_the_buckets(&w, &mut till, &buckets).await;
    // Nothing moves until as long after a loss as after a write.
    w.clock.advance_ms(MOVES_AFTER_MS + DAY_MS);
    follows_unlisted(&next, &mut shop).await;
    let mut judged = 0;
    while step(&w, &mut shop, &mut work).await {
        judged += 1;
    }
    assert!(records.iter().all(|one| live(&next, &one.record)));
    // Each takes a step.
    assert!(judged >= records.len(), "{judged}");
    before
}

/// Take the next step of `work`, and drop it once the app read `key` in `opened`, as a host may at
/// any time. `false` where the step ended before that.
async fn dropped_after(
    opened: &Opened,
    key: &[u8],
    app: &mut Paykit,
    work: &mut HistoryWork,
) -> bool {
    let mut step = pin!(app.next_history_step(work));
    poll_fn(|cx| {
        if opened.keys.lock().unwrap().iter().any(|read| read == key) {
            return Poll::Ready(true);
        }
        step.as_mut().poll(cx).map(|step| {
            assert!(step.unwrap().is_some(), "nothing read it");
            false
        })
    })
    .await
}

/// The shop's answer to the batch with a receipt is lost, and it is restored from a backup of then.
/// Whether that receipt was delivered is for its host to know, so a record with it stays until the
/// host is told, here for good, as the till wrote the record since. Where the receipt never
/// arrived, the shop credits the payment with another one, and that record moves.
#[tokio::test]
async fn test_history_payment_waits_for_its_receipt_of_before_a_restore() {
    for arrived in [true, false] {
        let (w, mut shop, mut wallet) = day_0().await;
        let mut till = w.join(&w.bob, "till", selling()).await;
        let sent = draft("1", w.clock.now_ms());
        let (request, record) = requested(&w, &mut shop, &mut wallet, sent).await;
        pays(&mut shop, &mut wallet, &request).await;
        let path = "/ops".into();
        w.bob.dispatch().fail_next(match arrived {
            true => Fault::LoseAnswer { path },
            false => Fault::Unanswered { path, after: 0 },
        });
        // Nor does the shop get to read what came of it.
        w.bob.dispatch().fail_next(Fault::Unreachable {
            path: "/records/".into(),
            after: 1,
        });
        let unanswered = shop.confirm_payment(&record).await.unwrap_err();
        assert!(unanswered.kept_batch().is_some());
        let backup = shop.backup().await.unwrap();
        drop(shop);
        read(&mut till).await;
        if arrived {
            let natural = natural_key::request_record(&request.payee, &request.request_hash);
            let held = till.app().shared_record(&record).await.unwrap().unwrap();
            let value = held.content.value().unwrap();
            writes_value(&mut till, &Side::Payee(None).record(&natural), value).await;
        }
        let mut shop = restored(&w, &w.bob, &backup).await;
        read(&mut shop).await;
        if !arrived {
            credits(&mut shop, &record).await;
        }
        let others = fill(&w, &mut till, &mut wallet).await;
        read(&mut shop).await;
        w.clock.advance_ms(MOVES_AFTER_MS + DAY_MS);
        idle(&w, &mut shop).await;
        let untold = shop.app().protocol_scan("paykit", b"ir/").await.unwrap();
        assert_eq!(untold.len(), 1, "{arrived}");
        assert_eq!(live(w.bob.dispatch(), &record), arrived);
        assert!(live_each(w.bob.dispatch(), &others).contains(&false));
    }
}

/// Bob's till on a store that a test can change.
async fn till_on(w: &World, kept: &Arc<dyn StateStore>) -> Paykit {
    let config = PaykitConfig::default();
    w.join_with(&w.bob, "till", selling(), config, Arc::clone(kept))
        .await
}

/// The same till, started again.
async fn started_again(w: &World, kept: &Arc<dyn StateStore>, till: Paykit) -> Paykit {
    let app_id = till.app_id();
    drop(till);
    let clock = Arc::clone(&w.clock);
    w.load_on_clock(&w.bob, Arc::clone(kept), app_id, clock)
        .await
}

/// A credited payment stays while the bucket with its settlement's mark is divergent: another own
/// app doesn't take what such a bucket says.
#[tokio::test]
async fn test_history_payment_waits_while_its_bucket_is_divergent() {
    let (w, _, mut wallet) = day_0().await;
    let kept = store();
    let mut till = till_on(&w, &kept).await;
    let sent = draft("1", w.clock.now_ms());
    let (_, record) = credited(&w, &mut till, &mut wallet, sent).await;
    let others = fill(&w, &mut till, &mut wallet).await;
    let payment = activity_at(&till, &record).await;
    let bucket = bucket_of(&till, payment.settlement.as_ref().unwrap().id().unwrap());
    let bucket = till.app().record_key(&bucket).unwrap();
    set_divergent(&kept, &till, &bucket, true);
    let mut till = started_again(&w, &kept, till).await;
    w.clock.advance_ms(MOVES_AFTER_MS + DAY_MS);
    idle(&w, &mut till).await;
    assert!(live_each(w.bob.dispatch(), &others).contains(&false));
    assert!(live(w.bob.dispatch(), &record));
}

/// A credited payment whose record was seen divergent stays until the shop's user confirms it.
#[tokio::test]
async fn test_history_payment_seen_divergent_waits_for_its_user() {
    let (w, _, mut wallet) = day_0().await;
    let kept = store();
    let mut till = till_on(&w, &kept).await;
    let sent = draft("1", w.clock.now_ms());
    let (_, record) = credited(&w, &mut till, &mut wallet, sent).await;
    let before = fill(&w, &mut till, &mut wallet).await;
    // The app looks at every record it holds when it starts.
    set_divergent(&kept, &till, &record, true);
    let mut till = started_again(&w, &kept, till).await;
    set_divergent(&kept, &till, &record, false);
    w.clock.advance_ms(MOVES_AFTER_MS + DAY_MS);
    idle(&w, &mut till).await;
    assert!(live_each(w.bob.dispatch(), &before).contains(&false));
    assert!(live(w.bob.dispatch(), &record));
    // The next credit shows it to the user as one that may hold a credit.
    let sent = draft("1", w.clock.now_ms());
    let (request, other) = requested(&w, &mut till, &mut wallet, sent).await;
    pays(&mut till, &mut wallet, &request).await;
    let refused = till.confirm_payment(&other).await.unwrap_err();
    confirm_refused(&mut till, &refused).await;
    credits(&mut till, &other).await;
    fill(&w, &mut till, &mut wallet).await;
    w.clock.advance_ms(MOVES_AFTER_MS + DAY_MS);
    idle(&w, &mut till).await;
    assert!(!live(w.bob.dispatch(), &record));
}

/// A payment without a request moves once credited with its mark. Its record names the settlement
/// before that, and a mark that names the payment is no credit without a receipt.
#[tokio::test]
async fn test_history_payment_without_a_request_moves() {
    for credited in [true, false] {
        payment_without_a_request(credited).await;
    }
}

async fn payment_without_a_request(credited: bool) {
    const REUSABLE: &str = "btc-lightning-bolt12";
    let (w, mut shop, mut wallet) = day_0().await;
    let targets = [wallet.app_id()];
    w.list_to_alice(&mut shop, &targets, list_version(1, 1))
        .await;
    read(&mut wallet).await;
    let options = PayOptions::default().with_endpoint(endpoint(REUSABLE));
    let payment = UnrequestedPayment::new(w.bob_id(), btc("0.0015")).with_options(options);
    wallet.pay_without_request(payment).await.outcome.unwrap();
    read(&mut shop).await;
    let ours = shop.payee_activity().await.unwrap().first().unwrap().record;
    if credited {
        credits(&mut shop, &ours).await;
    } else {
        let payment = activity_at(&shop, &ours).await;
        let settlement = payment.settlement.as_ref().unwrap().id().unwrap();
        let naming = shop.app().naming_key();
        let mark = SettlementMark {
            settlement: mark_settlement_tag(&settlement_tag(naming, settlement.as_bytes())),
            kind: OccurrenceKind::PaymentWithoutRequest.code(),
            occurrence: occurrence_tag(naming, &payment.natural_key(&w.bob_id()).unwrap()),
            day: 0,
        };
        writes_marks(&mut shop, settlement, &[mark]).await;
    }
    fill(&w, &mut shop, &mut wallet).await;
    w.clock.advance_ms(MOVES_AFTER_MS + DAY_MS);
    idle(&w, &mut shop).await;
    assert_eq!(!live(w.bob.dispatch(), &ours), credited);
}
