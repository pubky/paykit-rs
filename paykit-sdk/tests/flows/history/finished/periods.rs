//! Which records of a subscription move: a paid Billing Period's, once the request's record notes
//! it. The request's own never does, nor that of a period nobody paid (Paykit spec 6.1).

use std::sync::Arc;

use paykit_lib::derive::natural_key;
use paykit_lib::periods::PeriodRef;
use paykit_sdk::{HistoryWork, PayOutcome, Paykit, RequestRef};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::testing::Fault;
use pubky_dispatch_core::records::DAY_MS;
use serde_json::Value;

use super::payer::record_of;
use super::{fill, live, live_each, requested, started_again, step, till_on, FULL};
use crate::common::{draft, inject_raw_value, inject_value_sealed_at, store, FinishRestore, World};
use crate::credit_once::selling;
use crate::divergent::{confirm, set_divergent};
use crate::history::format::Side;
use crate::history::losses::follows_unlisted;
use crate::history::mover::{json, Mover, MOVES_AFTER_MS};
use crate::history::payee::credits;
use crate::history::payer::restored;
use crate::history::{day_0, idle, read, works};
use crate::period_payments::{
    by_policy, details, february, january, monthly, period_natural, periods, subscribed_to,
};
use crate::periods::{payee_request_at, writes_value};
use crate::provider_loss::{declare_loss, follow_loss};

/// The record of `side` of `period` of `request`, at one of the side's apps.
fn period_key(app: &Paykit, side: Side, request: &RequestRef, period: PeriodRef) -> [u8; 32] {
    let target = side.record(&period_natural(request, period));
    app.app().record_key(&target).unwrap()
}

/// `app` moves all that it may, also what fills another file.
async fn moves_all_it_can(w: &World, app: &mut Paykit) {
    for _ in 0..3 {
        idle(w, app).await;
    }
}

/// The wallet pays `period` automatically a day after it began, and the shop reads the proof: the
/// shop's record of it.
async fn pays_period(
    w: &World,
    shop: &mut Paykit,
    wallet: &mut Paykit,
    request: &RequestRef,
    period: PeriodRef,
) -> [u8; 32] {
    w.clock.set_ms(period.starts_at + DAY_MS);
    read(wallet).await;
    let paid = by_policy(wallet, request, period).await;
    assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
    read(shop).await;
    period_key(shop, Side::Payee(None), request, period)
}

/// The paid Billing Periods that the request's record at `key` notes at the Dispatch.
fn noted(reader: &Mover, key: &[u8; 32]) -> Value {
    json(&reader.value(key).unwrap())["paid_periods"].take()
}

/// The note of the Billing Periods from `first` to `last`.
fn one_range(first: PeriodRef, last: PeriodRef) -> Value {
    serde_json::json!([{ "first": first.start_secs(), "last": last.start_secs() }])
}

/// Each side moves the Billing Periods paid long ago while the subscription goes on, the last one
/// once it is old too. The request's record notes them, and stays for good, also cancelled.
#[tokio::test]
async fn test_history_subscription_keeps_its_request_and_moves_its_paid_periods() {
    let (w, mut shop, mut wallet) = day_0().await;
    let (request, payees) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
    let paid = periods(4);
    for period in &paid {
        let record = pays_period(&w, &mut shop, &mut wallet, &request, *period).await;
        credits(&mut shop, &record).await;
    }
    let sides = [
        (Side::Payee(None), &w.bob, payees),
        (Side::Payer, &w.alice, record_of(&wallet, &request)),
    ];
    for (at_ms, last) in [
        (paid[3].ends_at + MOVES_AFTER_MS - DAY_MS, 2),
        (paid[3].ends_at + 3 * MOVES_AFTER_MS, 3),
    ] {
        fill(&w, &mut shop, &mut wallet).await;
        w.clock.set_ms(at_ms);
        for ((side, signer, record), app) in sides.iter().zip([&mut shop, &mut wallet]) {
            moves_all_it_can(&w, app).await;
            let name = format!("reader-{last}");
            let reader = Mover::join(&w, signer, &name, side.clone(), app);
            for (index, period) in paid.iter().enumerate() {
                let key = period_key(app, side.clone(), &request, *period);
                let moved = usize::from(index <= last);
                assert_eq!(reader.moved(&key).len(), moved, "{index}");
                assert_eq!(reader.holds(&key), moved == 0, "{index}");
            }
            assert_eq!(noted(&reader, record), one_range(paid[0], paid[last]));
        }
        if last == 2 {
            shop.cancel_sent_request(&payees, None).await.unwrap();
            read(&mut wallet).await;
        }
    }
}

/// A Billing Period nobody paid stays, whatever its deadline and also once the subscription is
/// cancelled, and so does the payee's record of one that it hasn't credited. Neither is noted.
#[tokio::test]
async fn test_history_period_not_paid_or_not_credited_stays() {
    let (w, mut shop, mut wallet) = day_0().await;
    let plan = monthly().with_period_deadline_s(45 * DAY_MS / 1_000);
    let (request, payees) = subscribed_to(&w, &mut shop, &mut wallet, plan).await;
    let sent = details(january(), "lnbc1invoice", january().ends_at);
    shop.send_period_details(&payees, sent).await.unwrap();
    let march = periods(3)[2];
    pays_period(&w, &mut shop, &mut wallet, &request, february()).await;
    let credited = pays_period(&w, &mut shop, &mut wallet, &request, march).await;
    credits(&mut shop, &credited).await;
    shop.cancel_sent_request(&payees, None).await.unwrap();
    read(&mut wallet).await;
    // The oldest move first, by their deadlines too.
    w.clock.set_ms(march.starts_at + 46 * DAY_MS);
    fill(&w, &mut shop, &mut wallet).await;
    w.clock.advance_ms(MOVES_AFTER_MS + DAY_MS);
    let own = record_of(&wallet, &request);
    for (side, signer, app, record, stays, note) in [
        (
            Side::Payee(None),
            &w.bob,
            &mut shop,
            payees,
            [true, true, false],
            one_range(march, march),
        ),
        (
            Side::Payer,
            &w.alice,
            &mut wallet,
            own,
            [true, false, false],
            one_range(february(), march),
        ),
    ] {
        moves_all_it_can(&w, app).await;
        let reader = Mover::join(&w, signer, "reader", side.clone(), app);
        let keys = [january(), february(), march];
        let keys = keys.map(|period| period_key(app, side.clone(), &request, period));
        assert_eq!(live_each(signer.dispatch(), &keys), stays);
        assert_eq!(noted(&reader, &record), note);
    }
}

/// The request's record notes the Billing Periods in a write of its own, before any of their
/// records goes, on either side. While they fill no file, it notes none. A period's record needn't
/// name the period beside its messages: a payee's doesn't, and another app may write a payer's so.
#[tokio::test]
async fn test_history_periods_are_noted_before_they_move() {
    for side in [Side::Payee(None), Side::Payer] {
        let (w, mut shop, mut wallet) = day_0().await;
        let (request, payees) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
        let (signer, noting) = match side {
            Side::Payer => (&w.alice, record_of(&wallet, &request)),
            Side::Payee(_) => (&w.bob, payees),
        };
        let reader = {
            let app = match side {
                Side::Payer => &wallet,
                Side::Payee(_) => &shop,
            };
            Mover::join(&w, signer, "reader", side.clone(), app)
        };
        let mut records = Vec::new();
        for period in [january(), february()] {
            let credited = pays_period(&w, &mut shop, &mut wallet, &request, period).await;
            credits(&mut shop, &credited).await;
            let app = match side {
                Side::Payer => &wallet,
                Side::Payee(_) => &shop,
            };
            let record = period_key(app, side.clone(), &request, period);
            let mut value = json(&reader.value(&record).unwrap());
            let members = value.as_object_mut().unwrap();
            let named = ["request_hash", "billing_period"].map(|name| members.remove(name));
            if named.iter().flatten().any(|member| !member.is_null()) {
                assert_eq!(side, Side::Payer);
                let target = side.record(&period_natural(&request, period));
                reader.overwrite(&target, &serde_json::to_vec(&value).unwrap());
            }
            records.push(record);
        }
        // Nobody pays these, so they don't move, though they are as many as one file holds.
        for _ in 0..FULL {
            let unpaid = draft("1", w.clock.now_ms());
            requested(&w, &mut shop, &mut wallet, unpaid).await;
        }
        w.clock.set_ms(february().ends_at + MOVES_AFTER_MS + DAY_MS);
        let before = reader.version(&noting);
        for app in [&mut shop, &mut wallet] {
            moves_all_it_can(&w, app).await;
        }
        assert_eq!(reader.version(&noting), before, "{side:?}");
        fill(&w, &mut shop, &mut wallet).await;
        w.clock.advance_ms(MOVES_AFTER_MS + DAY_MS);
        let app = match side {
            Side::Payer => &mut wallet,
            Side::Payee(_) => &mut shop,
        };
        read(app).await;
        let mut work = HistoryWork::idle();
        let mut seen = vec![([true; 2], Value::Null)];
        while step(&w, app, &mut work).await {
            let live = [0, 1].map(|index| live(signer.dispatch(), &records[index]));
            seen.push((live, noted(&reader, &noting)));
        }
        seen.dedup();
        let note = one_range(january(), february());
        let expected = [
            ([true; 2], Value::Null),
            ([true; 2], note.clone()),
            ([false; 2], note),
        ];
        assert_eq!(seen, expected, "{side:?}");
    }
}

/// A Billing Period whose note the Dispatch refuses stays, and nothing else. The app tries again
/// once it is opened again.
#[tokio::test]
async fn test_history_period_waits_for_its_note() {
    let (w, _, mut wallet) = day_0().await;
    let kept = store();
    let mut till = till_on(&w, &kept).await;
    let (request, payees) = subscribed_to(&w, &mut till, &mut wallet, monthly()).await;
    let period = pays_period(&w, &mut till, &mut wallet, &request, january()).await;
    credits(&mut till, &period).await;
    let others = fill(&w, &mut till, &mut wallet).await;
    w.clock.set_ms(january().ends_at + MOVES_AFTER_MS + DAY_MS);
    read(&mut till).await;
    w.bob.dispatch().fail_next(Fault::Error {
        path: "/ops".into(),
        code: pubky_dispatch_core::http::ErrorCode::TooLarge,
        current: Value::Null,
    });
    works(&*w.homeserver, &mut till, HistoryWork::idle()).await;
    fill(&w, &mut till, &mut wallet).await;
    w.clock.advance_ms(MOVES_AFTER_MS + DAY_MS);
    let reader = Mover::join(&w, &w.bob, "reader", Side::Payee(None), &till);
    moves_all_it_can(&w, &mut till).await;
    assert!(live_each(w.bob.dispatch(), &others).contains(&false));
    assert!(live(w.bob.dispatch(), &period));
    assert_eq!(noted(&reader, &payees), Value::Null);
    let mut till = started_again(&w, &kept, till).await;
    fill(&w, &mut till, &mut wallet).await;
    w.clock.advance_ms(MOVES_AFTER_MS + DAY_MS);
    moves_all_it_can(&w, &mut till).await;
    assert!(!live(w.bob.dispatch(), &period));
    assert_eq!(noted(&reader, &payees), one_range(january(), january()));
}

/// Of two subscriptions one is noted first. The other's record turns divergent then: nothing is
/// written over it before its user has seen it, and its Billing Period stays.
#[tokio::test]
async fn test_history_note_waits_while_the_request_is_divergent() {
    let (w, _, mut wallet) = day_0().await;
    let kept = store();
    let mut till = till_on(&w, &kept).await;
    let mut subscriptions = Vec::new();
    for _ in 0..2 {
        w.clock.advance_ms(1_000);
        subscriptions.push(subscribed_to(&w, &mut till, &mut wallet, monthly()).await);
    }
    let mut records = Vec::new();
    for (request, payees) in &subscriptions {
        let period = pays_period(&w, &mut till, &mut wallet, request, january()).await;
        credits(&mut till, &period).await;
        records.push((*payees, period));
    }
    w.clock.set_ms(january().ends_at);
    fill(&w, &mut till, &mut wallet).await;
    w.clock.advance_ms(MOVES_AFTER_MS + DAY_MS);
    read(&mut till).await;
    let reader = Mover::join(&w, &w.bob, "reader", Side::Payee(None), &till);
    let mut work = HistoryWork::idle();
    while records
        .iter()
        .all(|(payees, _)| noted(&reader, payees).is_null())
    {
        assert!(step(&w, &mut till, &mut work).await);
    }
    records.sort_by_key(|(payees, _)| noted(&reader, payees).is_null());
    let [(first, one), (second, other)] = records[..] else {
        panic!("{} records", records.len());
    };
    let notes = [first, second].map(|request| noted(&reader, &request));
    assert!(!notes[0].is_null() && notes[1].is_null(), "{notes:?}");
    set_divergent(&kept, &till, &second, true);
    while step(&w, &mut till, &mut work).await {}
    // The later run puts another record into the place of the one that stays.
    idle(&w, &mut till).await;
    assert_eq!(live_each(w.bob.dispatch(), &[one, other]), [false, true]);
    assert!(noted(&reader, &second).is_null());
}

/// After a provider loss another own app's upload can conflict with the request's record, which only
/// a read shows. The wallet reads it again before the note: it writes none over such a conflict, nor
/// where the Dispatch refuses that read. The Billing Period stays then, and nothing else does.
#[tokio::test]
async fn test_history_loss_note_ends_no_conflict_unseen() {
    for (conflicts, is_refused) in [(false, false), (true, false), (false, true)] {
        let (w, mut shop, mut wallet) = day_0().await;
        let tablet = w.wallet("tablet").await.app_id();
        let (request, _) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
        pays_period(&w, &mut shop, &mut wallet, &request, january()).await;
        let period = period_key(&wallet, Side::Payer, &request, january());
        let noting = record_of(&wallet, &request);
        w.clock.set_ms(january().ends_at);
        fill(&w, &mut shop, &mut wallet).await;
        let listed = wallet.requests().await.unwrap().entries;
        let others = listed.iter().filter(|one| !one.recurring);
        let others: Vec<_> = others.map(|one| one.record).collect();
        let mut reader = Mover::join(&w, &w.alice, "reader", Side::Payer, &wallet);
        read(&mut wallet).await;
        let next = declare_loss(&w);
        follow_loss(&mut wallet).await;
        reader.goes_on_at(Arc::clone(&next), w.clock.now_ms());
        w.clock.advance_ms(3 * MOVES_AFTER_MS);
        read(&mut wallet).await;
        if conflicts {
            next.make_divergent(tablet, noting, [7; 32]).unwrap();
        }
        if is_refused {
            next.fail_next(Fault::Error {
                path: "/records/".into(),
                code: pubky_dispatch_core::http::ErrorCode::PermissionMissing,
                current: Value::Null,
            });
        }
        for _ in 0..3 {
            works(&*w.homeserver, &mut wallet, HistoryWork::idle()).await;
        }
        let case = format!("conflicts {conflicts}, refused {is_refused}");
        let stays = conflicts || is_refused;
        assert_eq!(noted(&reader, &noting).is_null(), stays, "{case}");
        assert_eq!(live(&next, &period), stays, "{case}");
        assert!(live_each(&next, &others).contains(&false), "{case}");
    }
}

/// Alice's Dispatch was lost, and her phone brought her Billing Period to the new one, but not the
/// request's record, which notes it as paid and which the wallet still holds. The period stays, as
/// the record that another own app brings back may not have the note. It moves once the note is
/// there.
#[tokio::test]
async fn test_history_loss_period_waits_until_its_request_is_back() {
    let (w, mut shop, mut wallet) = day_0().await;
    let mut phone = w.wallet("phone").await;
    let mut tablet = w.wallet("tablet").await;
    let (request, _) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
    pays_period(&w, &mut shop, &mut wallet, &request, january()).await;
    let period = period_key(&wallet, Side::Payer, &request, january());
    let noting = record_of(&wallet, &request);
    w.clock.set_ms(january().ends_at);
    fill(&w, &mut shop, &mut wallet).await;
    let natural = natural_key::request_record(&request.payee, &request.request_hash);
    let mover = Mover::join(&w, &w.alice, "mover", Side::Payer, &wallet);
    mover.note(&natural, &[january()]);
    let listed = wallet.requests().await.unwrap().entries;
    let others = listed.iter().filter(|one| !one.recurring);
    let others: Vec<_> = others.map(|one| one.record).collect();
    for app in [&mut wallet, &mut phone, &mut tablet] {
        read(app).await;
    }

    let next = declare_loss(&w);
    follow_loss(&mut phone).await;
    next.drop_record(&noting).unwrap();
    w.clock.advance_ms(3 * MOVES_AFTER_MS);
    follows_unlisted(&next, &mut wallet).await;
    // It has read the payments there, but doesn't know yet that the request's record is missing.
    let paid = listed.iter().filter(|one| !one.recurring);
    let paid =
        paid.map(|one| natural_key::request_record(&one.request.payee, &one.request.request_hash));
    for natural in paid.chain([period_natural(&request, january())]) {
        let target = Side::Payer.record(&natural);
        wallet.app_mut().read_record(&target).await.unwrap();
    }
    works(&*w.homeserver, &mut wallet, HistoryWork::idle()).await;
    assert!(live(&next, &period));
    follow_loss(&mut wallet).await;
    moves_all_it_can(&w, &mut wallet).await;
    let copy = wallet.app().shared_record(&noting).await.unwrap().unwrap();
    assert!(!json(copy.content.value().unwrap())["paid_periods"].is_null());
    assert!(!live(&next, &noting) && live(&next, &period));
    assert!(live_each(&next, &others).contains(&false));

    follow_loss(&mut tablet).await;
    assert!(live(&next, &noting));
    fill(&w, &mut shop, &mut wallet).await;
    w.clock.advance_ms(3 * MOVES_AFTER_MS);
    moves_all_it_can(&w, &mut wallet).await;
    assert!(!live(&next, &period));
}

/// The shop is stopped after any number of the steps of a move and restored from a backup of that
/// moment, while the till moves too, both at once from then on. Each Billing Period is at the
/// Dispatch, or whole in a file and noted.
#[tokio::test]
async fn test_history_periods_moved_by_two_apps_are_noted() {
    let mut ended = false;
    let mut steps = 0;
    while !ended {
        let (w, mut shop, mut wallet) = day_0().await;
        let mut till = w.join(&w.bob, "till", selling()).await;
        let (request, payees) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
        let paid = periods(3);
        let mut records = Vec::new();
        for period in &paid {
            let record = pays_period(&w, &mut shop, &mut wallet, &request, *period).await;
            credits(&mut shop, &record).await;
            records.push(record);
        }
        w.clock.set_ms(paid[2].ends_at);
        fill(&w, &mut shop, &mut wallet).await;
        w.clock.advance_ms(MOVES_AFTER_MS + DAY_MS);
        read(&mut till).await;
        read(&mut shop).await;
        let mut work = HistoryWork::idle();
        for _ in 0..steps {
            ended = !step(&w, &mut shop, &mut work).await;
        }
        let backup = shop.backup().await.unwrap();
        drop(shop);
        let mut shop = restored(&w, &w.bob, &backup).await;
        read(&mut shop).await;
        shop.finish_restore().await.unwrap();
        let mut both = [HistoryWork::idle(), HistoryWork::idle()];
        let mut moving = true;
        while moving {
            moving = false;
            for (app, work) in [&mut shop, &mut till].into_iter().zip(&mut both) {
                moving |= step(&w, app, work).await;
            }
        }
        let reader = Mover::join(&w, &w.bob, "reader", Side::Payee(None), &shop);
        assert_eq!(live_each(w.bob.dispatch(), &records), [false; 3], "{steps}");
        for record in &records {
            assert!(!reader.moved(record).is_empty(), "{steps}");
        }
        assert_eq!(noted(&reader, &payees), one_range(paid[0], paid[2]));
        for mut app in [shop, till] {
            read(&mut app).await;
            assert!(app.app().flagged_writes().await.unwrap().is_empty());
            assert_eq!(app.app().alarm(), None);
        }
        steps += 1;
    }
}

/// Where the Dispatch holds a write of a request's record that this app doesn't take, the
/// request's Billing Periods stay, and nothing else. They go once the app reads that record again,
/// without a restart.
#[tokio::test]
async fn test_history_request_in_doubt_holds_back_its_own_periods() {
    let (w, mut shop, mut wallet) = day_0().await;
    let mut till = w.join(&w.bob, "till", selling()).await;
    let (request, payees) = subscribed_to(&w, &mut till, &mut wallet, monthly()).await;
    w.clock.set_ms(january().starts_at + DAY_MS);
    read(&mut wallet).await;
    let paid = by_policy(&mut wallet, &request, january()).await;
    assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
    read(&mut till).await;
    let period = period_key(&till, Side::Payee(None), &request, january());
    credits(&mut till, &period).await;
    w.clock.set_ms(january().ends_at);
    let others = fill(&w, &mut till, &mut wallet).await;
    read(&mut shop).await;
    let held = till.app().shared_record(&payees).await.unwrap().unwrap();
    let value = held.content.value().unwrap();
    let at = payee_request_at(&request);
    inject_value_sealed_at(&w.bob, "shop", &mut shop, &at, value, &[7; 32]).await;
    w.clock.advance_ms(MOVES_AFTER_MS + DAY_MS);
    idle(&w, &mut till).await;
    assert!(live(w.bob.dispatch(), &period));
    assert!(live_each(w.bob.dispatch(), &others).contains(&false));
    inject_raw_value(&w.bob, "shop", &mut shop, &at, value).await;
    fill(&w, &mut till, &mut wallet).await;
    w.clock.advance_ms(MOVES_AFTER_MS + DAY_MS);
    idle(&w, &mut till).await;
    assert!(!live(w.bob.dispatch(), &period));
}

/// A Billing Period that the wallet's copy of its request's record notes already stays while the
/// Dispatch holds a write there that the wallet doesn't take, or no such record: what is there may
/// lack the note. It goes once the wallet reads that record again, without a restart.
#[tokio::test]
async fn test_history_period_noted_stays_while_its_request_is_in_doubt() {
    for is_deleted in [false, true] {
        let (w, mut shop, mut wallet) = day_0().await;
        let mut tablet = w.wallet("tablet").await;
        let (request, _) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
        pays_period(&w, &mut shop, &mut wallet, &request, january()).await;
        let period = period_key(&wallet, Side::Payer, &request, january());
        let noting = record_of(&wallet, &request);
        w.clock.set_ms(january().ends_at);
        fill(&w, &mut shop, &mut wallet).await;
        w.clock.advance_ms(MOVES_AFTER_MS + DAY_MS);
        let other = Mover::join(&w, &w.alice, "other", Side::Payer, &wallet);
        read(&mut wallet).await;
        // The wallet stops after the note, before it moves the period's record.
        let mut work = HistoryWork::idle();
        while noted(&other, &noting).is_null() {
            assert!(step(&w, &mut wallet, &mut work).await);
        }
        assert!(live(w.alice.dispatch(), &period));
        let value = other.value(&noting).unwrap();
        let natural = natural_key::request_record(&request.payee, &request.request_hash);
        let at = Side::Payer.record(&natural);
        if is_deleted {
            let version = other.version(&noting);
            other.delete_if(&noting, version, Vec::new()).unwrap();
        } else {
            inject_value_sealed_at(&w.alice, "tablet", &mut tablet, &at, &value, &[7; 32]).await;
        }
        idle(&w, &mut wallet).await;
        assert!(live(w.alice.dispatch(), &period), "deleted {is_deleted}");
        inject_raw_value(&w.alice, "tablet", &mut tablet, &at, &value).await;
        fill(&w, &mut shop, &mut wallet).await;
        w.clock.advance_ms(MOVES_AFTER_MS + DAY_MS);
        idle(&w, &mut wallet).await;
        assert!(!live(w.alice.dispatch(), &period), "deleted {is_deleted}");
    }
}

/// Alice's Dispatch was lost, and her phone brought a write of the subscription's record to the new
/// one that the wallet never held. Nothing proves when it was made, so the wallet pays the
/// subscription's periods by hand alone. No note ends that: a period paid long ago stays, until a
/// later write has a date.
#[tokio::test]
async fn test_history_loss_note_ends_no_doubt_about_its_request() {
    let (w, mut shop, mut wallet) = day_0().await;
    let mut phone = w.wallet("phone").await;
    let (request, _) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
    pays_period(&w, &mut shop, &mut wallet, &request, january()).await;
    let period = period_key(&wallet, Side::Payer, &request, january());
    let noting = record_of(&wallet, &request);
    w.clock.set_ms(january().ends_at);
    fill(&w, &mut shop, &mut wallet).await;
    read(&mut phone).await;
    let natural = natural_key::request_record(&request.payee, &request.request_hash);
    let at = Side::Payer.record(&natural);
    let held = phone.app().shared_record(&noting).await.unwrap().unwrap();
    let value = held.content.value().unwrap();
    writes_value(&mut phone, &at, value).await;

    let next = declare_loss(&w);
    follow_loss(&mut phone).await;
    follow_loss(&mut wallet).await;
    let held = wallet.app().shared_record(&noting).await.unwrap().unwrap();
    assert!(!held.authenticated && !held.doubtful);
    let listed = wallet.requests().await.unwrap().entries;
    let others = listed.iter().filter(|one| !one.recurring);
    let others: Vec<_> = others.map(|one| one.record).collect();
    w.clock.advance_ms(3 * MOVES_AFTER_MS);
    moves_all_it_can(&w, &mut wallet).await;
    assert!(live_each(&next, &others).contains(&false));
    let held = wallet.app().shared_record(&noting).await.unwrap().unwrap();
    let kept = json(held.content.value().unwrap());
    assert!(!held.authenticated && kept["paid_periods"].is_null());
    assert!(live(&next, &period));

    read(&mut phone).await;
    writes_value(&mut phone, &at, value).await;
    fill(&w, &mut shop, &mut wallet).await;
    w.clock.advance_ms(3 * MOVES_AFTER_MS);
    moves_all_it_can(&w, &mut wallet).await;
    assert!(!live(&next, &period));
}

/// While the wallet's user hasn't confirmed what its subscription's record holds, seen divergent,
/// the Billing Periods paid stay too.
#[tokio::test]
async fn test_history_periods_wait_while_their_request_is_divergent() {
    let (w, mut shop, _) = day_0().await;
    let kept = store();
    let mut wallet = w.wallet_on("phone", Arc::clone(&kept)).await;
    let (request, _) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
    w.clock.set_ms(january().starts_at + DAY_MS);
    read(&mut wallet).await;
    let paid = by_policy(&mut wallet, &request, january()).await;
    assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
    let period = period_key(&wallet, Side::Payer, &request, january());
    set_divergent(&kept, &wallet, &record_of(&wallet, &request), true);
    for divergent in [true, false] {
        if !divergent {
            let held = record_of(&wallet, &request);
            confirm(&mut wallet, &held).await.unwrap();
        }
        fill(&w, &mut shop, &mut wallet).await;
        w.clock.advance_ms(31 * DAY_MS + MOVES_AFTER_MS);
        moves_all_it_can(&w, &mut wallet).await;
        assert_eq!(live(w.alice.dispatch(), &period), divergent);
    }
}
