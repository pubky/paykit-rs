//! What an app reads at the Homeserver before its user acts, and what it does with a file (Paykit
//! spec 6.1, "Not here", "Joining" and "Automatic payments").

use std::sync::Arc;

use paykit_lib::derive::natural_key;
use paykit_lib::records::{ActivityRecord, ActivitySide};
use paykit_sdk::{HistoryWork, PayOptions, PayOutcome, Paykit, Refusal, RequestRef};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::testing::{Fault, ScriptedDispatch};
use pubky_dispatch_core::message::MessagePlaintext;
use pubky_dispatch_core::records::DAY_MS;

use super::format::{Kind, Side};
use super::mover::{json, Dated, Mover, MOVES_AFTER_MS};
use super::payer::a_year_on;
use super::periods::{by_user, confirmed_by_january, record as period_record};
use super::{
    by_hand, by_hand_over, day_0, doubt, idle, idle_at, payments, pays_by_itself, read, wallet_at,
    works, Folder, NoFolder, Sent, MONTH_MS,
};
use crate::common::{FinishRestore, World};
use crate::divergent::confirm;
use crate::period_payments::{
    by_policy, by_user as pays_period, february, january, monthly, periods, subscribed_to,
};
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

/// Alice cancelled a subscription, and its record moved. The request comes again to a wallet
/// without the folder, whose user accepts it: nobody could tell of the cancellation. A wallet with
/// the folder finds it before its user pays a period, refuses the payment and writes the
/// cancellation into the record (Paykit spec 6.1, "Here counts").
#[tokio::test]
async fn test_history_stop_behind_a_manual_acceptance_refuses_each_period() {
    let (w, mut shop, mut wallet) = day_0().await;
    let mut plan = monthly();
    plan.proposal_expires_at_ms = None;
    let (request, _) = subscribed_to(&w, &mut shop, &mut wallet, plan).await;
    wallet.cancel_request(&request, None).await.unwrap();
    let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
    let natural = natural_key::request_record(&request.payee, &request.request_hash);
    let record = mover.key(&natural);
    let asked = asked(&w, &mover, &record);
    w.clock.advance_ms(MONTH_MS);
    mover.run(&[(record, 0)]);
    drop(wallet);

    let own = NoFolder::of(&w);
    own.says(Folder::NotApproved);
    let mut without = wallet_at(&w, "without", Arc::clone(&own)).await;
    w.deliver(&w.bob, "shop", &w.alice, &[without.app_id()], &asked);
    read(&mut without).await;
    looks_up(&own, &mut without, &request).await;
    without.accept_subscription(&request).await.unwrap();

    let mut with = w.wallet("with").await;
    read(&mut with).await;
    let itself = by_policy(&mut with, &request, february()).await;
    assert!(itself.is_err(), "{itself:?}");
    let options = PayOptions::default();
    let paid = by_user(&*w.homeserver, &mut with, &request, february(), options).await;
    let refused = paid.unwrap_err().refusal().cloned();
    assert_eq!(refused, Some(Refusal::Cancelled));
    let held = json(&mover.value(&record).unwrap());
    assert!(!held["cancellation"].is_null());
    assert_eq!(payments(&w), 0);
}

/// The signed request that the record at `key` holds.
fn asked(w: &World, mover: &Mover, key: &[u8; 32]) -> MessagePlaintext {
    let held = mover.value(key).unwrap();
    let held = ActivityRecord::read(&held, &w.alice_id(), ActivitySide::Payer).unwrap();
    held.request.unwrap().plaintext().clone()
}

/// What a wallet does before its user accepts `request`.
async fn looks_up(own: &NoFolder, wallet: &mut Paykit, request: &RequestRef) {
    works(own, wallet, HistoryWork::before(*request, None)).await;
}

/// The part of the index with the subscription's time is lost, so no wallet will ever tell
/// whether it was stopped. After a provider loss its user's confirmation alone decides, and its
/// later periods are paid by themselves (Paykit spec 6.1, "Automatic payments").
#[tokio::test]
async fn test_history_loss_subscription_goes_on_where_that_part_of_the_index_is_lost() {
    let (w, mut shop, mut wallet) = day_0().await;
    let other = Sent::new(&w, "other", None);
    other.comes_to(&w, &mut wallet).await;
    by_hand(&w, &mut wallet, &other.request).await.unwrap();
    let mut plan = monthly();
    plan.proposal_expires_at_ms = None;
    let (request, _) = subscribed_to(&w, &mut shop, &mut wallet, plan).await;
    let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
    let moved = other.payer_record(&mover);
    w.clock.set_ms(january().starts_at + MOVES_AFTER_MS);
    mover.run(&[moved]);
    mover.lose_part(&moved.0, w.clock.now_ms());
    read(&mut wallet).await;
    declare_loss(&w);
    follow_loss(&mut wallet).await;
    wallet.finish_restore().await.unwrap();
    idle(&w, &mut wallet).await;
    let paid = confirmed_by_january(&*w.homeserver, &mut wallet, &request).await;
    assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
    w.clock.set_ms(february().starts_at + 5 * DAY_MS);
    read(&mut wallet).await;
    let paid = by_policy(&mut wallet, &request, february()).await;
    assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
    assert_eq!(payments(&w), 3);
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
        let mut files = Vec::new();
        for value in values {
            mover.overwrite(&Side::Payer.record(&sent.natural_key()), &value);
            w.clock.advance_ms(MONTH_MS);
            mover.run(&[record]);
            let listed = mover.files_of(&mover.root().unwrap(), &record.0);
            files.extend(listed.into_iter().find(|file| !files.contains(file)));
        }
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

/// A subscription that alice's wallet accepted. Her tablet was off since before another own app
/// moves its record.
struct Behind {
    w: World,
    wallet: Paykit,
    tablet: Paykit,
    /// The tablet's Homeserver.
    own: Arc<NoFolder>,
    mover: Mover,
    request: RequestRef,
    record: [u8; 32],
}

impl Behind {
    /// The tablet read the acceptance too, or the request alone.
    async fn new(accepted: bool) -> Self {
        let w = World::new();
        let mut shop = w.shop().await;
        let own = NoFolder::of(&w);
        own.says(Folder::There);
        let mut wallet = w.wallet("wallet").await;
        let mut tablet = wallet_at(&w, "tablet", Arc::clone(&own)).await;
        let sent = shop.send_request(w.alice_id(), monthly()).await.unwrap();
        let request = sent.request.unwrap();
        read(&mut wallet).await;
        read(&mut tablet).await;
        wallet.accept_subscription(&request).await.unwrap();
        if accepted {
            read(&mut tablet).await;
        }
        let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
        let natural = natural_key::request_record(&request.payee, &request.request_hash);
        let record = mover.key(&natural);
        Self {
            w,
            wallet,
            tablet,
            own,
            mover,
            request,
            record,
        }
    }

    /// Write `value` over the subscription's record.
    fn overwrite(&self, value: &[u8]) {
        let (payee, hash) = (&self.request.payee, &self.request.request_hash);
        let target = Side::Payer.record(&natural_key::request_record(payee, hash));
        self.mover.overwrite(&target, value);
    }

    /// Another own app moves `records`.
    fn moves(&self, records: &[Dated]) {
        let ended = self.w.clock.now_ms().max(january().ends_at);
        self.w.clock.set_ms(ended + MOVES_AFTER_MS);
        self.mover.run(records);
    }

    /// The provider is lost with the wallet. The tablet brings its own copy of the subscription's
    /// record to the next one, which this returns.
    async fn lose_provider(&mut self) -> Arc<ScriptedDispatch> {
        let next = declare_loss(&self.w);
        self.mover
            .goes_on_at(Arc::clone(&next), self.w.clock.now_ms());
        follow_loss(&mut self.tablet).await;
        self.tablet.finish_restore().await.unwrap();
        assert!(self.mover.holds(&self.record));
        next
    }

    /// The subscription's record at the Dispatch.
    fn held(&self) -> serde_json::Value {
        json(&self.mover.value(&self.record).unwrap())
    }
}

/// What the Homeserver has of a history file with a subscription's record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InFile {
    Record,
    /// Something else at the record's key.
    Another,
    /// No such file.
    Nothing,
}

/// After a provider loss the later periods of a subscription are never paid by themselves where a
/// file lists it, whatever the file holds: only the record of a subscription that is over moves.
/// Where the files list other records alone, its user's confirmation lets them go on. A file is
/// read once, however often the wallet is idle, also one that isn't there or has something else at
/// the subscription's key.
#[tokio::test]
async fn test_history_loss_listed_subscription_pays_no_period_by_itself() {
    for files in [
        &[][..],
        &[InFile::Record],
        &[InFile::Another],
        &[InFile::Nothing],
        &[InFile::Record, InFile::Another],
    ] {
        let mut it = Behind::new(true).await;
        let accepted = it.mover.value(&it.record).unwrap();
        if files.is_empty() {
            let other = Sent::new(&it.w, "other", None);
            other.comes_to(&it.w, &mut it.wallet).await;
            by_hand(&it.w, &mut it.wallet, &other.request)
                .await
                .unwrap();
            it.moves(&[other.payer_record(&it.mover)]);
        }
        let before = payments(&it.w);
        for file in files {
            it.overwrite(match file {
                InFile::Another => NO_RECORD,
                _ => &accepted,
            });
            it.moves(&[(it.record, 0)]);
            if *file == InFile::Nothing {
                let root = it.mover.root().unwrap();
                for name in it.mover.files_of(&root, &it.record) {
                    it.mover.lose(Kind::Records, &name);
                }
            }
        }
        it.lose_provider().await;
        for _ in 0..3 {
            idle_at(&*it.own, &mut it.tablet).await;
        }
        assert_eq!(it.own.files_asked(&Side::Payer), files.len(), "{files:?}");
        let paid = confirmed_by_january(&*it.own, &mut it.tablet, &it.request).await;
        assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
        let july = periods(7)[6];
        it.w.clock.set_ms(july.starts_at + DAY_MS);
        read(&mut it.tablet).await;
        let itself = by_policy(&mut it.tablet, &it.request, july).await;
        let goes_on = matches!(itself, Ok(PayOutcome::Paid { .. }));
        assert_eq!(goes_on, files.is_empty(), "{files:?} {itself:?}");
        assert_eq!(payments(&it.w) - before, if goes_on { 2 } else { 1 });
    }
}

/// The files that the tablet read after a provider loss show no stop. Then another own app joins
/// the index it knew, which lists a file with the cancellation. The tablet reads that one too, and
/// shows the subscription as cancelled from then on.
#[tokio::test]
async fn test_history_loss_file_that_is_listed_later_is_read_too() {
    let mut it = Behind::new(true).await;
    let accepted = it.mover.value(&it.record).unwrap();
    it.wallet.cancel_request(&it.request, None).await.unwrap();
    let mut cancelled = it.mover.begin(&[(it.record, 0)]);
    it.overwrite(&accepted);
    it.moves(&[(it.record, 0)]);
    it.lose_provider().await;
    idle_at(&*it.own, &mut it.tablet).await;
    let paid = confirmed_by_january(&*it.own, &mut it.tablet, &it.request).await;
    assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");

    let file = it.mover.write_file(&cancelled);
    let begun = it.mover.begin(&[]);
    cancelled.roots = begun.roots.clone();
    let root = it.mover.write_index(&cancelled, &file);
    it.mover.point(&begun, &root).unwrap();
    let july = periods(7)[6];
    it.w.clock.set_ms(july.starts_at + DAY_MS);
    read(&mut it.tablet).await;
    let itself = by_policy(&mut it.tablet, &it.request, july).await;
    assert!(itself.is_err(), "{itself:?}");
    idle_at(&*it.own, &mut it.tablet).await;
    let itself = by_policy(&mut it.tablet, &it.request, july).await;
    let refused = itself.unwrap_err().refusal().cloned();
    assert_eq!(refused, Some(Refusal::Cancelled));
    assert_eq!(payments(&it.w), 1);
}

/// January was paid, and the subscription is for payment by hand alone. Both are in a file that the
/// tablet reads before its user pays January. The Dispatch is away when the tablet writes what its
/// record of the subscription lacks. It still knows of January's proof, and writes the rest later.
#[tokio::test]
async fn test_history_loss_failed_write_loses_no_proof_that_was_read() {
    let mut it = Behind::new(true).await;
    let paid = by_policy(&mut it.wallet, &it.request, january()).await;
    assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
    let held = it.mover.value(&it.record).unwrap();
    let mut held = ActivityRecord::read(&held, &it.w.alice_id(), ActivitySide::Payer).unwrap();
    held.manual_only = true;
    it.overwrite(&held.to_json().unwrap());
    let paid = period_record(&it.mover, &it.request, january());
    it.moves(&[(it.record, 0), paid]);
    let root = it.mover.root().unwrap();
    let file = it.mover.files_of(&root, &it.record)[0];
    let bytes = it.mover.stored(Kind::Records, &file);
    let next = it.lose_provider().await;
    // The idle tablet reads the index, and the file isn't there yet.
    it.mover.lose(Kind::Records, &file);
    idle_at(&*it.own, &mut it.tablet).await;
    it.mover.keep(Kind::Records, &file, bytes);
    let asked = it.own.files_asked(&Side::Payer);
    let mut work = HistoryWork::before(it.request, Some(january()));
    while let Ok(Some(step)) = it.tablet.next_history_step(&mut work).await {
        let answer = step.run(&*it.own).await;
        if it.own.files_asked(&Side::Payer) > asked {
            next.fail_next(Fault::Unreachable {
                path: "/ops".into(),
                after: 0,
            });
        }
        let finished = it.tablet.finish_history_step(&mut work, answer).await;
        if finished.is_err() {
            break;
        }
    }
    assert_eq!(it.own.files_asked(&Side::Payer), asked + 1);
    assert!(it.held()["manual_only"] != true);
    let options = PayOptions::default();
    let again = pays_period(&mut it.tablet, &it.request, january(), options).await;
    let refused = again.unwrap_err().refusal().cloned();
    assert_eq!(refused, Some(Refusal::AlreadyPaid));
    idle_at(&*it.own, &mut it.tablet).await;
    assert_eq!(it.held()["manual_only"], true);
    assert_eq!(payments(&it.w), 1);
}

/// The Dispatch refuses the write of a cancellation from a file, as another own app wrote first. The
/// tablet makes it again the next time it is idle, without reading the file again.
#[tokio::test]
async fn test_history_loss_refused_stop_is_written_again() {
    let mut it = Behind::new(true).await;
    it.wallet.cancel_request(&it.request, None).await.unwrap();
    it.moves(&[(it.record, 0)]);
    it.lose_provider().await;
    read(&mut it.tablet).await;
    it.mover.write_again(&it.record);
    works(&*it.own, &mut it.tablet, HistoryWork::idle()).await;
    assert!(it.held()["cancellation"].is_null());
    idle_at(&*it.own, &mut it.tablet).await;
    assert!(!it.held()["cancellation"].is_null());
    assert_eq!(it.own.files_asked(&Side::Payer), 1);
}

/// The record of a subscription is divergent after a provider loss, so what was uploaded may hold
/// a stop that nobody sees. Until its user confirmed it, the tablet writes a stop from a file into
/// it and nothing else (Paykit spec 6, "Divergent records").
#[tokio::test]
async fn test_history_loss_divergent_record_takes_only_a_stop_from_a_file() {
    for cancelled in [false, true] {
        let mut it = Behind::new(false).await;
        if cancelled {
            it.wallet.cancel_request(&it.request, None).await.unwrap();
        }
        it.moves(&[(it.record, 0)]);
        let next = it.lose_provider().await;
        idle_at(&*it.own, &mut it.tablet).await;
        next.make_divergent([0x5a; 16], it.record, [1; 32]).unwrap();
        read(&mut it.tablet).await;
        let work = HistoryWork::before(it.request, None);
        works(&*it.own, &mut it.tablet, work).await;
        assert!(it.held()["response"].is_null(), "{cancelled}");
        assert_eq!(!it.held()["cancellation"].is_null(), cancelled);
        confirm(&mut it.tablet, &it.record).await.unwrap();
        idle_at(&*it.own, &mut it.tablet).await;
        assert!(!it.held()["response"].is_null(), "{cancelled}");
    }
}
