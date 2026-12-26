//! Which of the payer's records an app moves (Paykit spec 6.1): those of payments made, never one
//! that another attempt may still pay, or that an Allowance still counts by.

use std::collections::BTreeSet;
use std::sync::Arc;

use paykit_lib::collections::Collection;
use paykit_lib::derive::natural_key;
use paykit_sdk::rail::{Behaviour, Rail};
use paykit_sdk::{
    AppScopes, HistoryWork, PayOptions, PayOutcome, Paykit, Refusal, RequestRef, UnrequestedPayment,
};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::testing::Fault;
use pubky_dispatch_core::history::HistoryFile;
use pubky_dispatch_core::records::DAY_MS;

use super::{
    credited, fill, fill_with_the_last, live, live_each, names_nobody, pays, requested, step,
    undated, FULL,
};
use crate::allowance_executor::{first_grant, first_grant_in, terms};
use crate::common::{
    btc, draft, endpoint, list_version, reconcile_listed, refuse_writes, store, FinishRestore,
    World,
};
use crate::divergent::set_divergent;
use crate::history::format::{Kind, Side};
use crate::history::losses::follows_unlisted;
use crate::history::mover::{json, Mover, MOVES_AFTER_MS};
use crate::history::payee::credits;
use crate::history::payer::restored;
use crate::history::{
    by_hand, by_hand_over, day_0, doubt, idle, idle_at, payments, pays_by_itself, read, works,
    Folder, NoFolder, Sent,
};
use crate::provider_loss::{declare_loss, follow_loss};

const REUSABLE: &str = "btc-lightning-bolt12";

/// The key of `wallet`'s record of `request`.
pub(super) fn record_of(wallet: &Paykit, request: &RequestRef) -> [u8; 32] {
    let natural = natural_key::request_record(&request.payee, &request.request_hash);
    let target = Side::Payer.record(&natural);
    wallet.app().record_key(&target).unwrap()
}

/// A month after the last write of `app`'s records so far, once enough requests were paid that a
/// file is full, the host is idle.
async fn moves(w: &World, shop: &mut Paykit, app: &mut Paykit) {
    fill(w, shop, app).await;
    w.clock.advance_ms(MOVES_AFTER_MS + DAY_MS);
    idle(w, app).await;
}

/// `wallet` pays `request` by hand, and the method `behaves` so.
async fn attempts(
    w: &World,
    wallet: &mut Paykit,
    request: &RequestRef,
    behaves: Behaviour,
) -> PayOutcome {
    w.rail.next(behaves);
    let options = PayOptions::default();
    wallet.pay_request(request, options).await.outcome.unwrap()
}

/// Of the payer's requests only one that is paid goes, with its proof in the record.
#[tokio::test]
async fn test_history_payer_moves_payments_made_alone() {
    let (w, mut shop, mut wallet) = day_0().await;
    let mut requests = Vec::new();
    for kind in 0..6 {
        let sent = match kind {
            // Nobody pays this one before its deadline.
            2 => draft("1", w.clock.now_ms()),
            _ => undated(),
        };
        requests.push(requested(&w, &mut shop, &mut wallet, sent).await);
    }
    // 0: paid. 1: its attempt stays open.
    pays(&mut shop, &mut wallet, &requests[0].0).await;
    let open = attempts(&w, &mut wallet, &requests[1].0, Behaviour::Hang).await;
    assert!(matches!(open, PayOutcome::Pending { .. }), "{open:?}");
    // 3: rejected. 4: cancelled. 5: can still be paid.
    wallet.reject_request(&requests[3].0, None).await.unwrap();
    let cancelled = shop.cancel_sent_request(&requests[4].1, None).await;
    cancelled.unwrap();
    read(&mut wallet).await;
    moves(&w, &mut shop, &mut wallet).await;
    let keys: Vec<_> = requests
        .iter()
        .map(|(request, _)| record_of(&wallet, request))
        .collect();
    let stays = [false, true, true, true, true, true];
    assert_eq!(live_each(w.alice.dispatch(), &keys), stays);
    let written = w.homeserver.paths(&w.alice_id(), "/priv/");
    assert!(!written.is_empty());
    for path in written {
        assert!(path.starts_with("/priv/paykit/v1/payer/history/"), "{path}");
    }
}

/// Another attempt on a paid request, which the method reported as failed, may still turn out paid.
/// The record goes once the method says failed when asked, and stays while it says pending or can't
/// answer. The method isn't asked about these again each time the app is idle.
#[tokio::test]
async fn test_history_payer_keeps_a_failed_attempt_its_method_isnt_done_with() {
    let (w, mut shop, mut wallet) = day_0().await;
    let mut failed = Vec::new();
    let mut keys = Vec::new();
    for _ in 0..3 {
        let sent = draft("1", w.clock.now_ms());
        let (request, _) = requested(&w, &mut shop, &mut wallet, sent).await;
        let outcome = attempts(&w, &mut wallet, &request, Behaviour::Fail).await;
        failed.push(outcome.attempt_id());
        pays(&mut shop, &mut wallet, &request).await;
        keys.push(record_of(&wallet, &request));
    }
    w.rail.report_lookup_pending(&failed[1]);
    w.rail.set_lookup_unavailable(&failed[2], true);
    fill(&w, &mut shop, &mut wallet).await;
    w.clock.advance_ms(MOVES_AFTER_MS + DAY_MS);
    // The file isn't written the first time, so the idle work begins again.
    w.homeserver.fail_writes(1, false);
    idle(&w, &mut wallet).await;
    assert!(live(w.alice.dispatch(), &keys[0]));
    let asked = || [1, 2].map(|at| w.rail.lookups_asked(&failed[at]));
    let before = asked();
    idle(&w, &mut wallet).await;
    assert_eq!(asked(), before);
    let stays = [false, true, true];
    assert_eq!(live_each(w.alice.dispatch(), &keys), stays);
}

/// A restore can lose what the app knew of its own attempt, made since the backup, which the claim
/// of a paid request still shows as `failed`. The record goes once a payment method whose history
/// survives a restore says failed when asked. What another method says of it may be from before the
/// restore, so the record stays, also where the method declares so only as it answers.
#[tokio::test]
async fn test_history_payer_keeps_a_failed_attempt_lost_in_a_restore() {
    for survives in [
        [true; 3],
        [true, false, false],
        [true, false, true],
        [false; 3],
    ] {
        failed_attempt_lost_in_a_restore(survives).await;
    }
}

/// Whether the method declares that its history `survives` a restore: before it is asked, when its
/// answer is judged, and after that.
async fn failed_attempt_lost_in_a_restore(survives: [bool; 3]) {
    let (w, mut shop, mut wallet) = day_0().await;
    let declared = w.rail.declaration();
    let [before, judged, after] = survives.map(|one| declared.with_history_survives_restore(one));
    w.rail.set_declaration(before);
    let sent = draft("1", w.clock.now_ms());
    let (request, _) = requested(&w, &mut shop, &mut wallet, sent).await;
    let backup = wallet.backup().await.unwrap();
    let failed = attempts(&w, &mut wallet, &request, Behaviour::Fail).await;
    pays(&mut shop, &mut wallet, &request).await;
    let sent = draft("1", w.clock.now_ms());
    let (other, _) = credited(&w, &mut shop, &mut wallet, sent).await;
    fill(&w, &mut shop, &mut wallet).await;
    drop(wallet);
    let mut wallet = restored(&w, &w.alice, &backup).await;
    reconcile_listed(&mut wallet).await;
    wallet.finish_restore().await.unwrap();
    w.clock.advance_ms(MOVES_AFTER_MS + DAY_MS);
    let asked = w.rail.lookups_asked(&failed.attempt_id());
    let rail = Arc::clone(&w.rail);
    w.rail.during_next_lookup(move || {
        rail.declare_once(judged);
        rail.set_declaration(after);
    });
    idle(&w, &mut wallet).await;
    let is_asked = w.rail.lookups_asked(&failed.attempt_id()) > asked;
    assert_eq!(is_asked, survives[0]);
    let keys = [request, other].map(|request| record_of(&wallet, &request));
    let stays = survives != [true; 3];
    assert_eq!(live_each(w.alice.dispatch(), &keys), [stays, false]);
}

/// An app moves no record whose claim shows another own app's `failed` attempt: only the app that
/// made one can ask its method about it. That app moves the record.
#[tokio::test]
async fn test_history_payer_leaves_the_attempts_of_another_app() {
    let (w, mut shop, mut wallet) = day_0().await;
    let mut tablet = w.wallet("tablet").await;
    let (request, _) = requested(&w, &mut shop, &mut tablet, undated()).await;
    attempts(&w, &mut tablet, &request, Behaviour::Fail).await;
    read(&mut wallet).await;
    // The user pays over the doubt that the attempt leaves.
    let shown = doubt(by_hand(&w, &mut wallet, &request).await);
    let over = PayOptions::default().with_may_be_paid_confirmed(shown);
    let paid = by_hand_over(&*w.homeserver, &mut wallet, &request, over).await;
    assert_eq!(paid, Ok(()));
    read(&mut shop).await;
    let (other, _) = credited(&w, &mut shop, &mut wallet, undated()).await;
    // Read after the move, the request would come again and open a record.
    read(&mut tablet).await;
    let keys = [request, other].map(|request| record_of(&wallet, &request));
    for (app, stays) in [(wallet, [true, false]), (tablet, [false, false])] {
        let mut app = app;
        moves(&w, &mut shop, &mut app).await;
        assert_eq!(live_each(w.alice.dispatch(), &keys), stays);
    }
}

/// Two payments under an Allowance, both paid with their proofs in the records. One is `done` in
/// the ledger and goes. The other is still `failed` there, so only its proof counts it against
/// the limit, and it stays. An app that can't read the ledger moves neither.
#[tokio::test]
async fn test_history_payer_keeps_a_proof_the_ledger_doesnt_count() {
    let (w, mut wallet, mut shop, allowance) = Box::pin(first_grant()).await;
    // The user pays this one by hand.
    let sent = draft("1", w.clock.now_ms());
    let (by_hand, _) = requested(&w, &mut shop, &mut wallet, sent).await;
    pays(&mut shop, &mut wallet, &by_hand).await;
    let mut keys = vec![record_of(&wallet, &by_hand)];
    for counted in [true, false] {
        w.clock.advance_ms(60_001);
        let sent = draft("1", w.clock.now_ms());
        let (request, _) = requested(&w, &mut shop, &mut wallet, sent).await;
        if !counted {
            w.rail.next(Behaviour::Fail);
        }
        let paid = Box::pin(wallet.pay_under_allowance(&request, &allowance)).await;
        let attempt = paid.outcome.unwrap().attempt_id();
        if !counted {
            // Another own app that shares the method finds it paid, and writes the proof.
            w.rail.complete_after_failure(&attempt);
            wallet.app_mut().receive(None).await.unwrap();
            let mut tablet = w.wallet("tablet").await;
            Box::pin(tablet.reconcile()).await.unwrap();
            read(&mut wallet).await;
        }
        keys.push(record_of(&wallet, &request));
    }
    let paying = w.wallet("paying").await;
    for (mut app, stays) in [
        (paying, [false, true, true]),
        (wallet, [false, false, true]),
    ] {
        moves(&w, &mut shop, &mut app).await;
        assert_eq!(live_each(w.alice.dispatch(), &keys), stays);
    }
}

/// A ledger that was seen divergent counts nothing until its user confirms it, also after another
/// write of it: the payment it lists as `done` stays, with its proof.
#[tokio::test]
async fn test_history_payer_keeps_a_proof_beside_a_ledger_in_doubt() {
    for doubted in [false, true] {
        let kept = store();
        let granted = first_grant_in(Arc::clone(&kept), terms());
        let (w, mut wallet, mut shop, allowance) = Box::pin(granted).await;
        w.clock.advance_ms(60_001);
        let sent = draft("1", w.clock.now_ms());
        let (request, _) = requested(&w, &mut shop, &mut wallet, sent).await;
        let paid = Box::pin(wallet.pay_under_allowance(&request, &allowance)).await;
        paid.outcome.unwrap();
        let ledgers = Collection::AllowanceLedgers.name();
        let ledger = wallet.app().records_of(ledgers).await.unwrap()[0].key;
        if doubted {
            set_divergent(&kept, &wallet, &ledger, true);
            let app_id = wallet.app_id();
            drop(wallet);
            let clock = Arc::clone(&w.clock);
            let again = w.load_on_clock(&w.alice, Arc::clone(&kept), app_id, clock);
            wallet = again.await;
            set_divergent(&kept, &wallet, &ledger, false);
        }
        moves(&w, &mut shop, &mut wallet).await;
        let record = record_of(&wallet, &request);
        assert_eq!(live(w.alice.dispatch(), &record), doubted);
    }
}

/// Alice's Dispatch was lost, and her phone brought her payments to the new one, but not her
/// Allowance's ledger, which the wallet still holds. A payment under the Allowance stays, as the
/// ledger that another own app brings back may not count it.
#[tokio::test]
async fn test_history_loss_payment_waits_for_its_ledger() {
    let (w, mut wallet, mut shop, allowance) = Box::pin(first_grant()).await;
    let executes = AppScopes::new().allowance_execute().build().unwrap();
    let mut phone = Box::pin(w.join(&w.alice, "phone", executes)).await;
    w.clock.advance_ms(60_001);
    let sent = draft("1", w.clock.now_ms());
    let (request, _) = requested(&w, &mut shop, &mut wallet, sent).await;
    let paid = Box::pin(wallet.pay_under_allowance(&request, &allowance)).await;
    paid.outcome.unwrap();
    let record = record_of(&wallet, &request);
    let ledgers = Collection::AllowanceLedgers.name();
    let ledger = wallet.app().records_of(ledgers).await.unwrap()[0].key;
    let sent = draft("1", w.clock.now_ms());
    let (other, _) = credited(&w, &mut shop, &mut wallet, sent).await;
    let other = record_of(&wallet, &other);
    fill(&w, &mut shop, &mut wallet).await;
    read(&mut phone).await;

    let next = declare_loss(&w);
    Box::pin(follow_loss(&mut phone)).await;
    next.drop_record(&ledger).unwrap();
    Box::pin(follows_unlisted(&next, &mut wallet)).await;
    Box::pin(follow_loss(&mut wallet)).await;
    w.clock.advance_ms(MOVES_AFTER_MS + DAY_MS);
    idle(&w, &mut wallet).await;
    let copy = wallet.app().shared_record(&ledger).await.unwrap().unwrap();
    assert!(copy.content.value().is_some() && !live(&next, &ledger));
    assert_eq!(live_each(&next, &[record, other]), [true, false]);
}

/// An app that executes Allowances, whose method gives the payer's complete history, needs every
/// proof here to tell whose a payment of that history is: it moves none of them. The same while the
/// method can't say whether it gives one.
#[tokio::test]
async fn test_history_payer_keeps_its_proofs_for_a_complete_history() {
    let (w, mut wallet, mut shop, _) = Box::pin(first_grant()).await;
    let sent = draft("1", w.clock.now_ms());
    let (request, _) = requested(&w, &mut shop, &mut wallet, sent).await;
    pays(&mut shop, &mut wallet, &request).await;
    let record = record_of(&wallet, &request);
    w.rail.set_history_unavailable(true);
    moves(&w, &mut shop, &mut wallet).await;
    assert!(live(w.alice.dispatch(), &record));
    w.rail.set_history_unavailable(false);
    w.rail.set_history_payer(wallet.identity());
    moves(&w, &mut shop, &mut wallet).await;
    assert!(live(w.alice.dispatch(), &record));
    // One that executes no Allowance moves it.
    let mut paying = w.wallet("paying").await;
    moves(&w, &mut shop, &mut paying).await;
    assert!(!live(w.alice.dispatch(), &record));
}

/// Another own app was stopped when its file of one record was listed, before it deleted the
/// record. The wallet deletes it once it could read the file, though too little is finished for
/// another one.
#[tokio::test]
async fn test_history_payer_ends_the_move_another_app_began() {
    let (w, mut shop, mut wallet) = day_0().await;
    let over_ms = w.clock.now_ms() + DAY_MS;
    let sent = draft("1", w.clock.now_ms());
    let (request, _) = requested(&w, &mut shop, &mut wallet, sent).await;
    pays(&mut shop, &mut wallet, &request).await;
    let record = record_of(&wallet, &request);
    let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
    w.clock.advance_ms(DAY_MS + MOVES_AFTER_MS + DAY_MS);
    let begun = mover.begin(&[(record, over_ms)]);
    let mut file = HistoryFile::default();
    let value = mover.value(&record).unwrap();
    let collection = Collection::PayerActivity.name();
    assert!(file.add(collection, record, &value).unwrap());
    let file = mover.put(Kind::Records, &file.to_json().unwrap());
    let root = mover.write_index(&begun, &file);
    mover.point(&begun, &root).unwrap();
    assert!(mover.holds(&record));
    // The first time it reads the index. Then the file can't be read.
    idle(&w, &mut wallet).await;
    let away = NoFolder::of(&w);
    away.says(Folder::Away);
    idle_at(&*away, &mut wallet).await;
    assert!(away.files_asked(&Side::Payer) > 0);
    assert!(mover.holds(&record));
    idle(&w, &mut wallet).await;
    assert!(!mover.holds(&record));
    assert_eq!(mover.files_of(&mover.root().unwrap(), &record).len(), 1);
}

/// The same app, whose method gives no complete history, moves its paid records. It asks the method
/// once a file is full, and not before.
#[tokio::test]
async fn test_history_executor_without_a_complete_history_moves_its_proofs() {
    let (w, mut wallet, mut shop, _) = Box::pin(first_grant()).await;
    let sent = draft("1", w.clock.now_ms());
    let (request, _) = requested(&w, &mut shop, &mut wallet, sent).await;
    pays(&mut shop, &mut wallet, &request).await;
    w.clock.advance_ms(MOVES_AFTER_MS + DAY_MS);
    // The method answers once alone.
    w.rail.fail_history_after(1);
    idle(&w, &mut wallet).await;
    moves(&w, &mut shop, &mut wallet).await;
    assert!(!live(w.alice.dispatch(), &record_of(&wallet, &request)));
}

/// A phone that moves nothing itself takes the wallet's deletes as an own app's work, and pays
/// the next request as before.
#[tokio::test]
async fn test_history_phone_that_moves_nothing_flags_no_delete() {
    let (w, mut shop, mut wallet) = day_0().await;
    let mut phone = w.wallet("phone").await;
    let mut records = Vec::new();
    for _ in 0..FULL {
        let sent = draft("1", w.clock.now_ms());
        let (request, _) = requested(&w, &mut shop, &mut wallet, sent).await;
        pays(&mut shop, &mut wallet, &request).await;
        records.push(record_of(&wallet, &request));
    }
    read(&mut phone).await;
    assert_eq!(names_nobody(&phone, &records).await, 0);
    w.clock.advance_ms(MOVES_AFTER_MS + DAY_MS);
    idle(&w, &mut wallet).await;
    read(&mut phone).await;
    assert!(names_nobody(&phone, &records).await > 1);
    let sent = draft("1", w.clock.now_ms());
    let (request, _) = requested(&w, &mut shop, &mut phone, sent).await;
    pays(&mut shop, &mut phone, &request).await;
}

/// A payment without a request goes with its proof, and one that failed stays.
#[tokio::test]
async fn test_history_payer_moves_payments_without_a_request() {
    let (w, mut shop, mut wallet) = day_0().await;
    let targets = [wallet.app_id()];
    w.list_to_alice(&mut shop, &targets, list_version(1, 1))
        .await;
    read(&mut wallet).await;
    let mut keys = Vec::new();
    for behaves in [Behaviour::Succeed, Behaviour::Fail] {
        w.rail.next(behaves);
        let options = PayOptions::default().with_endpoint(endpoint(REUSABLE));
        let payment = UnrequestedPayment::new(w.bob_id(), btc("0.0015")).with_options(options);
        let made = wallet.pay_without_request(payment).await.outcome.unwrap();
        let attempt = made.attempt_id();
        let natural = natural_key::payer_payment_record(&w.alice_id(), &attempt);
        let key = wallet.app().record_key(&Side::Payer.record(&natural));
        keys.push(key.unwrap());
    }
    assert_eq!(live_each(w.alice.dispatch(), &keys), [true; 2]);
    moves(&w, &mut shop, &mut wallet).await;
    assert_eq!(live_each(w.alice.dispatch(), &keys), [false, true]);
}

/// A receipt that couldn't be written yet keeps the record of its payment without a request: with
/// the record gone it would never be written.
#[tokio::test]
async fn test_history_payment_without_a_request_waits_for_its_receipt() {
    let (w, mut shop, mut wallet) = day_0().await;
    let targets = [wallet.app_id()];
    w.list_to_alice(&mut shop, &targets, list_version(1, 1))
        .await;
    read(&mut wallet).await;
    let options = PayOptions::default().with_endpoint(endpoint(REUSABLE));
    let payment = UnrequestedPayment::new(w.bob_id(), btc("0.0015")).with_options(options);
    let made = wallet.pay_without_request(payment).await.outcome.unwrap();
    let natural = natural_key::payer_payment_record(&w.alice_id(), &made.attempt_id());
    let record = wallet.app().record_key(&Side::Payer.record(&natural));
    let record = record.unwrap();
    fill(&w, &mut shop, &mut wallet).await;
    // The shop credits it 25 days later, and alice's Dispatch refuses each write of the receipt.
    w.clock.advance_ms(25 * DAY_MS);
    read(&mut wallet).await;
    read(&mut shop).await;
    let theirs = shop.payee_activity().await.unwrap();
    let theirs = theirs.iter().find(|one| one.request_hash.is_none());
    credits(&mut shop, &theirs.unwrap().record).await;
    let app = wallet.app_mut();
    app.rotate().await.unwrap();
    app.flush_cursor().await.unwrap();
    refuse_writes(&w.alice, 2);
    wallet.receive(None).await.unwrap();
    // The app learns that time went on without reading its feed.
    w.clock.advance_ms(7 * DAY_MS);
    let target = Side::Payer.record(&natural);
    wallet.app_mut().read_record(&target).await.unwrap();
    let kept = wallet.app().protocol_scan("paykit", b"se/").await.unwrap();
    assert_eq!(kept.len(), 1);
    let payers = Collection::PayerActivity.name();
    let all = wallet.app().records_of(payers).await.unwrap();
    let all: Vec<_> = all.iter().map(|held| held.key).collect();
    works(&*w.homeserver, &mut wallet, HistoryWork::idle()).await;
    assert!(live_each(w.alice.dispatch(), &all).contains(&false));
    // The next read writes it.
    read(&mut wallet).await;
    let kept = wallet.app().protocol_scan("paykit", b"se/").await.unwrap();
    assert!(kept.is_empty() && live(w.alice.dispatch(), &record));
    let held = wallet.app().shared_record(&record).await.unwrap().unwrap();
    assert!(!json(held.content.value().unwrap())["receipt"].is_null());
}

/// The requests for a claim that the idle work of alice's `wallet` makes, once it read its feed,
/// where the client can read a claim again that it holds.
async fn claims_asked(w: &World, wallet: &mut Paykit) -> Vec<String> {
    read(wallet).await;
    let before = w.router.log().len();
    works(&*w.homeserver, wallet, HistoryWork::idle()).await;
    let mut asked = w.router.log().split_off(before);
    asked.retain(|line| line.contains("claims/"));
    asked
}

/// The idle work asks for no claim before the records fill a file, and for none twice, whether its
/// payment moves or stays, while the move can't be made. A Dispatch that doesn't answer only puts
/// it off.
#[tokio::test]
async fn test_history_payer_asks_for_each_claim_once() {
    let (w, mut shop, mut wallet) = day_0().await;
    // The tablet pays, so that the wallet holds no claim itself.
    let mut tablet = w.wallet("tablet").await;
    let sent = draft("1", w.clock.now_ms());
    let (request, _) = requested(&w, &mut shop, &mut tablet, sent).await;
    pays(&mut shop, &mut tablet, &request).await;
    let record = record_of(&tablet, &request);
    w.clock.advance_ms(MOVES_AFTER_MS + DAY_MS);
    assert!(claims_asked(&w, &mut wallet).await.is_empty());
    // This one stays: another own app's attempt on it failed.
    let (kept, _) = requested(&w, &mut shop, &mut tablet, undated()).await;
    attempts(&w, &mut tablet, &kept, Behaviour::Fail).await;
    pays(&mut shop, &mut tablet, &kept).await;
    let kept = record_of(&tablet, &kept);
    // The Dispatch isn't reached for the first one.
    fill(&w, &mut shop, &mut tablet).await;
    w.clock.advance_ms(MOVES_AFTER_MS + DAY_MS);
    read(&mut wallet).await;
    w.alice.dispatch().fail_next(Fault::Unreachable {
        path: "claims/".into(),
        after: 0,
    });
    idle(&w, &mut wallet).await;
    assert!(live(w.alice.dispatch(), &record));
    // The Homeserver takes no write at first: each is asked for once all the same.
    w.homeserver.fail_writes(1, false);
    let mut asked = claims_asked(&w, &mut wallet).await;
    assert!(live(w.alice.dispatch(), &record));
    assert!(asked.len() >= 3);
    for _ in 0..2 {
        asked.extend(claims_asked(&w, &mut wallet).await);
    }
    let mut once = BTreeSet::new();
    assert!(asked.iter().all(|line| once.insert(line)), "{asked:?}");
    let stays = [false, true];
    assert_eq!(live_each(w.alice.dispatch(), &[record, kept]), stays);
}

/// The Dispatch isn't reached for the last claim, and without that payment no file is full. The next
/// idle work asks for it, though no other record is due since.
#[tokio::test]
async fn test_history_payer_asks_again_for_the_claim_it_missed() {
    let (w, mut shop, mut wallet) = day_0().await;
    let mut tablet = w.wallet("tablet").await;
    let keys = fill_with_the_last(&w, &mut shop, &mut tablet, Collection::PayerActivity).await;
    w.clock.advance_ms(MOVES_AFTER_MS + DAY_MS);
    read(&mut wallet).await;
    w.alice.dispatch().fail_next(Fault::Unreachable {
        path: "claims/".into(),
        after: keys.len() - 1,
    });
    for (asked, moved) in [(keys.len(), false), (1, true)] {
        assert_eq!(claims_asked(&w, &mut wallet).await.len(), asked);
        assert_eq!(!live(w.alice.dispatch(), &keys[0]), moved);
    }
}

/// A request signed now, so long that [`FULL`] of them fill a file, which a test can deliver again.
fn long_sent(w: &World, reference: &str) -> Sent {
    w.clock.advance_ms(1_000);
    let body = serde_json::json!({
        "amount": { "asset": "btc", "value": "1" },
        "payment_reference": reference,
        "proposal_expires_at": null,
        "metadata": { "note": "n".repeat(12_000) },
        "payment_endpoints": { "btc-lightning-bolt11": "lnbc1invoice" }
    });
    let body = body.as_object().unwrap().clone();
    let kind = "paykit.payment_request";
    let plaintext = w.sign_as(&w.bob, "shop", &w.alice, kind, Vec::new(), body);
    let request = RequestRef {
        payee: w.bob_id(),
        request_hash: plaintext.hash(),
    };
    Sent {
        plaintext,
        request,
        at_ms: w.clock.now_ms(),
        until_ms: None,
    }
}

/// The wallet is stopped after any number of the steps of a move and restored from a backup of
/// that moment, while the tablet moves too: nobody pays a paid request again that comes again.
#[tokio::test]
async fn test_history_payer_move_stopped_anywhere_pays_nothing_again() {
    let mut ended = false;
    // Each of the first steps only judges one payment.
    let mut steps = FULL / 2;
    while !ended {
        let (w, _shop, mut wallet) = day_0().await;
        let mut tablet = w.wallet("tablet").await;
        let mut paid = Vec::new();
        for index in 0..FULL {
            let sent = long_sent(&w, &format!("order-{index}"));
            sent.comes_to(&w, &mut wallet).await;
            by_hand(&w, &mut wallet, &sent.request).await.unwrap();
            paid.push(sent);
        }
        w.clock.advance_ms(MOVES_AFTER_MS + DAY_MS);
        read(&mut tablet).await;
        read(&mut wallet).await;
        let mut work = HistoryWork::idle();
        for _ in 0..steps {
            ended = !step(&w, &mut wallet, &mut work).await;
        }
        let backup = wallet.backup().await.unwrap();
        idle(&w, &mut tablet).await;
        drop(wallet);
        let mut wallet = restored(&w, &w.alice, &backup).await;
        read(&mut wallet).await;
        wallet.finish_restore().await.unwrap();
        idle(&w, &mut wallet).await;
        let reader = Mover::join(&w, &w.alice, "reader", Side::Payer, &wallet);
        let records = paid.iter().map(|sent| record_of(&wallet, &sent.request));
        let records: Vec<_> = records.collect();
        let mut moved = records.iter().filter(|record| !reader.holds(record));
        assert!(moved.clone().next().is_some(), "{steps}");
        assert!(
            moved.all(|record| !reader.moved(record).is_empty()),
            "{steps}"
        );
        let before = payments(&w);
        for app in [&mut wallet, &mut tablet] {
            for sent in &paid {
                sent.comes_to(&w, app).await;
                assert!(!pays_by_itself(app, &sent.request).await, "{steps}");
                let again = by_hand(&w, app, &sent.request).await;
                assert_eq!(again, Err(Refusal::AlreadyPaid), "{steps}");
            }
        }
        assert_eq!(payments(&w), before, "{steps}");
        steps += 1;
    }
}
