//! The Billing Periods the record of a subscription's request notes as paid, whose own records
//! moved to the user's Homeserver (Paykit spec 6.1, "Not here" and "Paid periods"): shown paid,
//! or credited, and never paid or credited again, by an app that holds nothing else of them, and
//! with no claim left to say so. One the request's record doesn't note was never moved.

use std::sync::Arc;

use paykit_lib::collections::Collection;
use paykit_lib::derive::natural_key;
use paykit_lib::history::MOVED_AFTER_MS;
use paykit_lib::periods::PeriodRef;
use paykit_lib::records::{ActivityRecord, ActivitySide};
use paykit_lib::{AttemptId, Body};
use paykit_sdk::rail::Behaviour;
use paykit_sdk::{
    AppScopes, HeldForUserReason, NoticeKind, PayOptions, PayOutcome, Paykit, PaykitConfig,
    PaykitError, PeriodView, ReceiptDetails, Refusal, RequestRef, SettlementSubject, Stage,
    UserConfirmed, WaitingCalls,
};
use pubky_dispatch_client::app::{Collection as DispatchCollection, RecordContent, RecordTarget};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::testing::{Fault, TestSigner};
use pubky_dispatch_core::records::DAY_MS;

use crate::allowances::write_record;
use crate::common::{
    as_listed, day_window, finish_listing, reconcile_listed, refuse_writes, store, FinishRestore,
    ReadHook, World,
};
use crate::credit_once::selling;
use crate::handoff_reads::{aside, records_path};
use crate::not_here::{is_paid, moved_doubt, on_day_75, Paid};
use crate::over_a_delete::{credited_by_hand, write_then_delete};
use crate::period_payments::{
    by_policy, by_user, details, february, january, march, period_natural, period_record,
    request_record, subscribed, write_payer_record, StageStore,
};
use crate::periods::{inject_details, period_proof, period_proof_for_attempt};
use crate::protected_records::inject_proved_delete;
use crate::provider_loss::{executions, restored};
use crate::stored::kept;

/// The records of one side of a subscription: alice's as its payer, or bob's as its payee.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Side {
    Payer,
    Payee,
}

impl Side {
    fn target(self, natural: &[u8]) -> RecordTarget {
        let collection = match self {
            Self::Payer => Collection::PayerActivity,
            Self::Payee => Collection::PayeeActivity,
        };
        RecordTarget::new(
            DispatchCollection::new(collection.name(), collection.fixed_policy()),
            natural,
        )
    }

    fn signer(self, w: &World) -> &TestSigner {
        match self {
            Self::Payer => &w.alice,
            Self::Payee => &w.bob,
        }
    }
}

fn request_natural(request: &RequestRef) -> Vec<u8> {
    natural_key::request_record(&request.payee, &request.request_hash)
}

fn already_paid<T: std::fmt::Debug>(result: &paykit_sdk::Result<T>) -> bool {
    let refused = result.as_ref().err().and_then(PaykitError::refusal);
    matches!(refused, Some(Refusal::AlreadyPaid))
}

/// `app`, of the `side` of `request`, notes `periods` as paid in the request's record, as the app
/// that moves their records does first.
pub(crate) async fn notes(
    app: &mut Paykit,
    side: Side,
    request: &RequestRef,
    periods: &[PeriodRef],
) {
    let target = side.target(&request_natural(request));
    let key = app.app().record_key(&target).unwrap();
    app.app_mut().read_record(&target).await.unwrap();
    let held = app.app().shared_record(&key).await.unwrap().unwrap();
    let of = match side {
        Side::Payer => ActivitySide::Payer,
        Side::Payee => ActivitySide::Payee,
    };
    let value = held.content.value().unwrap();
    let mut record = ActivityRecord::read(value, &app.identity(), of).unwrap();
    let Some(Body::PaymentRequest(body)) = record.request.as_ref().map(|r| r.body().clone()) else {
        panic!("{record:?}");
    };
    for period in periods {
        assert!(record
            .paid_periods
            .add(body.recurrence.as_ref().unwrap(), period.start_secs()));
    }
    let value = record.to_json().unwrap();
    Box::pin(write_record(app, &target, Some(&value))).await;
}

/// An own app on `side` notes `period` as paid through `app`, where `noted`, and moves its record:
/// one that no app read before it was deleted.
async fn moves(
    w: &World,
    app: &mut Paykit,
    side: Side,
    request: &RequestRef,
    period: PeriodRef,
    noted: bool,
) {
    if noted {
        notes(app, side, request, &[period]).await;
    }
    let natural = period_natural(request, period);
    write_then_delete(side.signer(w), app, &side.target(&natural), &natural);
}

/// The period `views` shows, starting with `period`.
fn of(views: &[PeriodView], period: PeriodRef) -> Option<&PeriodView> {
    views.iter().find(|view| view.billing_period == period)
}

/// `app` has nothing of `period` but the note, and shows it paid.
fn is_noted(views: &[PeriodView], period: PeriodRef) -> bool {
    of(views, period).is_some_and(|view| {
        view.paid
            && view.record_unread
            && !view.may_be_paid
            && !view.being_paid_here
            && view.receipt.is_none()
            && view.details.is_empty()
    })
}

#[tokio::test]
async fn test_paid_periods_noted_one_is_shown_paid_and_never_paid_again() {
    // January is paid by nobody here and has no claim, so the note alone answers. Marked for
    // payment by hand only, the request's record notes it all the same.
    for manual_only in [false, true] {
        let w = World::new();
        let (mut wallet, _shop, request, _) = on_day_75(&w, true, false).await;
        if manual_only {
            let mut record = request_record(&w, &wallet, &request).await;
            record.manual_only = true;
            record.attempted_periods = vec![january().start_secs()];
            let natural = request_natural(&request);
            write_payer_record(&mut wallet, &natural, &record).await;
        }
        notes(&mut wallet, Side::Payer, &request, &[january()]).await;
        let mut phone = w.wallet("phone").await;
        finish_listing(&mut phone).await;
        for app in [&mut wallet, &mut phone] {
            let shown = as_listed(app, &request).await;
            assert!(is_noted(&shown.periods, january()), "{shown:?}");
            assert_eq!(shown.periods.len(), 1, "{shown:?}");
            let key = app
                .app()
                .record_key(&Side::Payer.target(&period_natural(&request, january())));
            assert_eq!(shown.periods[0].record, key.unwrap());
            assert!(!shown.periods[0].credited);
            let paid = by_user(app, &request, january(), PayOptions::default()).await;
            assert!(already_paid(&paid), "{manual_only}: {paid:?}");
            let paid = by_policy(app, &request, january()).await;
            assert!(paid.is_err(), "{manual_only}: {paid:?}");
        }
        assert_eq!(executions(&w), 0);
        // Only that one: March goes on by itself, unless the whole subscription is by hand.
        let paid = by_policy(&mut phone, &request, march()).await;
        assert_eq!(is_paid(&paid), !manual_only, "{paid:?}");
        let shown = as_listed(&phone, &request).await;
        assert!(is_noted(&shown.periods, january()), "{shown:?}");
    }
}

#[tokio::test]
async fn test_paid_periods_noted_one_is_shown_from_what_its_app_still_holds() {
    // The wallet paid January and keeps its copy over the delete: its receipt and details are
    // shown as before. Cancelled since, the subscription still lists it.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let (request, sale) = subscribed(&w, &mut shop, &mut wallet).await;
    let first = details(january(), "lnbc1january", january().ends_at);
    shop.send_period_details(&sale, first).await.unwrap();
    wallet.receive(None).await.unwrap();
    let paid = by_user(&mut wallet, &request, january(), PayOptions::default()).await;
    assert!(is_paid(&paid), "{paid:?}");
    shop.receive(None).await.unwrap();
    let record = shop.payee_activity().await.unwrap()[0].periods[0].record;
    assert!(shop.confirm_payment(&record).await.unwrap().is_some());
    wallet.receive(None).await.unwrap();
    let before = as_listed(&wallet, &request).await.periods;
    let sold = shop.payee_activity().await.unwrap()[0].periods.clone();
    assert!(before[0].paid && before[0].receipt.is_some() && !before[0].details.is_empty());
    assert!(sold[0].credited && sold[0].receipt.is_some() && !sold[0].details.is_empty());
    w.clock.advance_ms(75 * DAY_MS);
    for (app, side) in [(&mut wallet, Side::Payer), (&mut shop, Side::Payee)] {
        app.receive(None).await.unwrap();
        notes(app, side, &request, &[january()]).await;
        let natural = period_natural(&request, january());
        let target = side.target(&natural);
        inject_proved_delete(side.signer(&w), app, &target, &natural, "mover").await;
        app.receive(None).await.unwrap();
    }
    assert_eq!(as_listed(&wallet, &request).await.periods, before);
    assert_eq!(shop.payee_activity().await.unwrap()[0].periods, sold);
    wallet.cancel_request(&request, None).await.unwrap();
    assert_eq!(as_listed(&wallet, &request).await.periods, before);
}

#[tokio::test]
async fn test_paid_periods_payee_shows_a_noted_one_credited_and_does_nothing_for_it() {
    for noted in [true, false] {
        let w = World::new();
        let (mut wallet, mut shop, request, sale) = on_day_75(&w, false, true).await;
        if noted {
            notes(&mut shop, Side::Payee, &request, &[january()]).await;
        }
        let mut till = w.join(&w.bob, "till", selling()).await;
        finish_listing(&mut till).await;
        let shown = till.payee_activity().await.unwrap();
        assert_eq!((shown.entries.len(), shown.left_out), (1, 0));
        assert_eq!(is_noted(&shown[0].periods, january()), noted, "{shown:?}");
        assert!(shown[0].periods.iter().all(|period| period.credited));
        // Nothing of it is sent, and one the record doesn't note is due, however old it is.
        let until = w.clock.now_ms() + DAY_MS;
        for app in [&mut shop, &mut till] {
            let sent = details(january(), "lnbc1january", until);
            let sent = app.send_period_details(&sale, sent).await;
            assert_eq!(already_paid(&sent), noted, "{sent:?}");
            assert_eq!(sent.is_ok(), !noted, "{sent:?}");
            app.receive(None).await.unwrap();
        }
        let sent = details(february(), "lnbc1february", until);
        till.send_period_details(&sale, sent).await.unwrap();
        wallet.receive(None).await.unwrap();
        let shown = as_listed(&wallet, &request).await;
        let views: Vec<_> = shown.periods.iter().map(|p| p.details.len()).collect();
        assert_eq!(views, if noted { vec![1] } else { vec![2, 1] });
    }
}

#[tokio::test]
async fn test_paid_periods_details_of_a_noted_one_are_taken_with_no_effect() {
    // Read by the wallet before or after another own app noted January.
    for late in [false, true] {
        let w = World::new();
        let (mut wallet, mut shop, request, sale) = on_day_75(&w, true, false).await;
        let mut phone = w.wallet("phone").await;
        finish_listing(&mut phone).await;
        let until = w.clock.now_ms() + DAY_MS;
        let sent = details(january(), "lnbc1january", until);
        if late {
            shop.send_period_details(&sale, sent.clone()).await.unwrap();
        }
        moves(&w, &mut phone, Side::Payer, &request, january(), true).await;
        if late {
            // It read the delete ahead of the feed.
            let target = Side::Payer.target(&period_natural(&request, january()));
            wallet.app_mut().read_record(&target).await.unwrap();
        } else {
            shop.send_period_details(&sale, sent).await.unwrap();
        }
        for _ in 0..2 {
            wallet.receive(None).await.unwrap();
        }
        assert!(kept(&wallet, "pr/").await.is_empty(), "{late}");
        let shown = as_listed(&wallet, &request).await;
        assert!(is_noted(&shown.periods, january()), "{late}: {shown:?}");
    }
}

/// An app that reads the delete of January's record with no copy of it: on `side`, day 75, with a
/// hook at its reads, and another own app that moves the record.
struct Ahead {
    w: Arc<World>,
    reads: Arc<ReadHook>,
    app: Paykit,
    mover: Paykit,
    request: RequestRef,
    sale: [u8; 32],
}

async fn ahead(side: Side) -> Ahead {
    let w = Arc::new(World::new());
    let (wallet, shop, request, sale) = on_day_75(&w, false, false).await;
    let mover = match side {
        Side::Payer => wallet,
        Side::Payee => shop,
    };
    let reads = Arc::new(ReadHook::new(Arc::clone(&w.router)));
    let scopes = match side {
        Side::Payer => AppScopes::new().pay().build().unwrap(),
        Side::Payee => selling(),
    };
    let mut app = w
        .join_through(
            side.signer(&w),
            "tablet",
            scopes,
            PaykitConfig::default(),
            store(),
            reads.clone(),
        )
        .await;
    finish_listing(&mut app).await;
    Ahead {
        w,
        reads,
        app,
        mover,
        request,
        sale,
    }
}

impl Ahead {
    /// Once bob's app next read the request's record, another of his moves January's.
    fn moves_after_the_read(&self, noted: bool) {
        let target = Side::Payee.target(&request_natural(&self.request));
        let path = records_path(&self.app.app().record_key(&target).unwrap());
        let (w, request) = (Arc::clone(&self.w), self.request);
        self.reads.after_read(&path, move || {
            aside(move || async move {
                let mut mover = w.join(&w.bob, "phone", selling()).await;
                finish_listing(&mut mover).await;
                moves(&w, &mut mover, Side::Payee, &request, january(), noted).await;
            });
        });
    }
}

/// The payer's app holds the request's record from before the note, and reads the delete before it
/// pays. With the note it finds the period paid, and asks nothing. Without one nobody knows, so it
/// pays nothing by itself, and by hand only over the doubt.
#[tokio::test]
async fn test_paid_periods_payer_reads_the_note_again_after_the_delete() {
    for noted in [true, false] {
        let mut s = ahead(Side::Payer).await;
        moves(
            &s.w,
            &mut s.mover,
            Side::Payer,
            &s.request,
            january(),
            noted,
        )
        .await;
        let first: Paid = by_user(&mut s.app, &s.request, january(), PayOptions::default()).await;
        if noted {
            assert!(already_paid(&first), "{first:?}");
        }
        let itself = by_policy(&mut s.app, &s.request, january()).await;
        assert!(itself.is_err(), "{itself:?}");
        assert_eq!(executions(&s.w), 0);
        if !noted {
            let over = moved_doubt(&first);
            let paid = by_user(&mut s.app, &s.request, january(), over).await;
            assert!(is_paid(&paid), "{paid:?}");
            assert_eq!(executions(&s.w), 1);
        }
    }
}

/// The payee's app does the same before it sends details: none either way.
#[tokio::test]
async fn test_paid_periods_payee_reads_the_note_again_after_the_delete() {
    for noted in [true, false] {
        let mut s = ahead(Side::Payee).await;
        s.moves_after_the_read(noted);
        let until = s.w.clock.now_ms() + DAY_MS;
        let sent = details(january(), "lnbc1january", until);
        let refused = s.app.send_period_details(&s.sale, sent).await.unwrap_err();
        assert!(s.reads.fired());
        let moved = Refusal::HeldForUser(HeldForUserReason::RecordUnreadable(
            "Paykit spec 6.1: the period's record may have been moved",
        ));
        let expected = if noted { Refusal::AlreadyPaid } else { moved };
        assert_eq!(refused.refusal(), Some(&expected), "{noted}");
    }
}

/// The notices `shop` shows of a second payment, by the record they name.
async fn paid_twice(shop: &Paykit) -> Vec<[u8; 32]> {
    let notices = shop.notices().await.unwrap();
    notices
        .iter()
        .filter(|notice| notice.kind == NoticeKind::DuplicatePaymentProof)
        .map(|notice| match notice.settlement {
            Some(SettlementSubject::DuplicateProof { record }) => record,
            _ => panic!("{notice:?}"),
        })
        .collect()
}

/// A proof of a noted period credits nothing again. The one of the payment credited then says
/// nothing new, and one of another payment tells the user of it. The app read the delete ahead of
/// the note, or holds nothing of the period.
#[tokio::test]
async fn test_paid_periods_proof_of_a_noted_one_credits_nothing_again() {
    for (again, deleted) in [(true, false), (true, true), (false, false), (false, true)] {
        let mut s = ahead(Side::Payee).await;
        let request = s.request;
        let proves = |app: &Paykit, body: &serde_json::Map<String, serde_json::Value>| {
            let refs = vec![request.request_hash];
            let (kind, to) = ("paykit.payment_proof", [app.app_id()]);
            let w = &s.w;
            w.inject(&w.alice, "wallet", &w.bob, &to, kind, refs, body.clone())
        };
        // The payment of January, credited by the other app.
        let first = period_proof(&s.w, s.mover.app_id(), january()).await;
        proves(&s.mover, &first);
        s.mover.receive(None).await.unwrap();
        let record = s.mover.payee_activity().await.unwrap()[0].periods[0].record;
        assert!(s.mover.confirm_payment(&record).await.unwrap().is_some());
        // A copy of its proof, or the proof of another payment, on its way to the app.
        let other = AttemptId::from_bytes([8; 16]);
        let app_id = s.mover.app_id();
        let second = period_proof_for_attempt(&s.w, app_id, january(), other).await;
        proves(&s.app, if again { &first } else { &second });
        notes(&mut s.mover, Side::Payee, &request, &[january()]).await;
        let natural = period_natural(&request, january());
        let target = Side::Payee.target(&natural);
        inject_proved_delete(&s.w.bob, &s.mover, &target, &natural, "mover").await;
        if deleted {
            s.app.app_mut().read_record(&target).await.unwrap();
            let copy = s.app.app().shared_record(&record).await.unwrap().unwrap();
            assert_eq!(copy.content, RecordContent::Deleted);
        }
        for _ in 0..3 {
            s.app.receive(None).await.unwrap();
        }
        let case = format!("{again} {deleted}");
        assert!(kept(&s.app, "pr/").await.is_empty(), "{case}");
        let told = if again { vec![] } else { vec![record] };
        assert_eq!(paid_twice(&s.app).await, told, "{case}");
        let shown = s.app.payee_activity().await.unwrap();
        assert!(shown[0].periods[0].credited, "{case}: {shown:?}");
        assert_eq!(shown[0].periods.len(), 1, "{case}: {shown:?}");
        assert!(s.w.bob.dispatch().record(&record).unwrap().state.deleted);
    }
}

/// The note says that January is credited, and its record, opened by an app that hadn't read the
/// note, holds the proof of another payment. That payment is valid and credited to nothing else:
/// only the note stops a second credit, also one that the user confirmed. The app read the note
/// before, or learns of it as the service refuses its credit. The record is here, or deleted again.
#[tokio::test]
async fn test_paid_periods_another_payment_of_a_noted_one_is_never_credited() {
    for (late, deleted) in [(false, false), (true, false), (false, true), (true, true)] {
        let mut s = ahead(Side::Payee).await;
        let request = s.request;
        let other = AttemptId::from_bytes([8; 16]);
        let body = period_proof_for_attempt(&s.w, s.mover.app_id(), january(), other).await;
        let (kind, to) = ("paykit.payment_proof", [s.app.app_id()]);
        let refs = vec![request.request_hash];
        let w = &s.w;
        w.inject(&w.alice, "wallet", &w.bob, &to, kind, refs, body);
        s.app.receive(None).await.unwrap();
        let record = s.app.payee_activity().await.unwrap()[0].periods[0].record;
        // Without the note, the app would credit it.
        assert!(s.app.verify_payment(&record).await.unwrap().is_some());
        s.mover.receive(None).await.unwrap();
        notes(&mut s.mover, Side::Payee, &request, &[january()]).await;
        if deleted {
            let natural = period_natural(&request, january());
            let target = Side::Payee.target(&natural);
            inject_proved_delete(&s.w.bob, &s.mover, &target, &natural, "mover").await;
        }
        if !late {
            s.app.receive(None).await.unwrap();
        }
        let case = format!("{late} {deleted}");
        let seen = ReceiptDetails::new().with_maybe_credited_confirmed(UserConfirmed::new());
        let receipt = s.app.confirm_payment_with(&record, seen).await.unwrap();
        assert!(receipt.is_none(), "{case}: {receipt:?}");
        assert_eq!(paid_twice(&s.app).await, [record], "{case}");
        let shown = s.app.payee_activity().await.unwrap();
        assert!(shown[0].periods[0].receipt.is_none(), "{case}: {shown:?}");
    }
}

/// The Dispatch refused the app's write of details or a proof of January, so the client stored the
/// message. Another own app noted January since and moved its record. The app read that delete ahead
/// of its feed, whose next read ends before the note. It reads the request's record again before it
/// places the message, and writes no record: the payee is told of a second payment. While that read
/// fails, the message waits.
#[tokio::test]
async fn test_paid_periods_stored_message_of_a_noted_one_reads_the_note_first() {
    for (side, fails) in [
        (Side::Payer, false),
        (Side::Payer, true),
        (Side::Payee, false),
        (Side::Payee, true),
    ] {
        let case = format!("{side:?} {fails}");
        let mut s = ahead(side).await;
        let (w, request, to) = (Arc::clone(&s.w), s.request, [s.app.app_id()]);
        let proof = period_proof(&w, s.mover.app_id(), january()).await;
        let sends = |hash| match side {
            Side::Payer => inject_details(&w, &to, hash, january()),
            Side::Payee => {
                let (kind, body) = ("paykit.payment_proof", proof.clone());
                w.inject(&w.alice, "wallet", &w.bob, &to, kind, vec![hash], body);
            }
        };
        sends(request.request_hash);
        // Its first write, and the one tried again at the end of the same read.
        refuse_writes(side.signer(&w), 2);
        s.app.receive(None).await.unwrap();
        assert_eq!(kept(&s.app, "se/").await.len(), 1, "{case}");

        // A message of a request nobody knows, for the next read to end at.
        sends([7; 32]);
        moves(&w, &mut s.mover, side, &request, january(), true).await;
        let target = side.target(&period_natural(&request, january()));
        let record = s.app.app().record_key(&target).unwrap();
        s.app.app_mut().read_record(&target).await.unwrap();
        if fails {
            let parent = side.target(&request_natural(&request));
            let parent = s.app.app().record_key(&parent).unwrap();
            side.signer(&w).dispatch().fail_next(Fault::Unreachable {
                path: records_path(&parent),
                after: 0,
            });
        }
        let calls = WaitingCalls::default();
        let call = calls.add();
        let read = Box::pin(s.app.receive_until_called(&calls)).await.unwrap();
        assert!(read.report.more, "{case}");
        assert_eq!(
            kept(&s.app, "se/").await.len(),
            usize::from(fails),
            "{case}"
        );
        drop(call);
        for _ in 0..2 {
            let held = side.signer(&w).dispatch().record(&record).unwrap();
            assert!(held.state.deleted, "{case}");
            s.app.receive(None).await.unwrap();
        }
        assert!(kept(&s.app, "se/").await.is_empty(), "{case}");
        if side == Side::Payee {
            assert_eq!(paid_twice(&s.app).await, [record], "{case}");
        }
    }
}

/// Another own app noted January and moved its record while the wallet was off, for so long that
/// the Dispatch has forgotten the delete. The wallet comes to January's details before the note,
/// at their first read or as a message it stored: it opens no record on the request it holds from
/// before, and January is neither due nor paid.
#[tokio::test]
async fn test_paid_periods_details_open_no_record_of_one_noted_since() {
    for stored in [false, true] {
        let mut s = ahead(Side::Payer).await;
        let (w, request, to) = (Arc::clone(&s.w), s.request, [s.app.app_id()]);
        // One of a request nobody knows, from which the wallet knows the shop.
        inject_details(&w, &to, [7; 32], january());
        s.app.receive(None).await.unwrap();
        inject_details(&w, &to, request.request_hash, january());
        if stored {
            // Its first write, and the one tried again at the end of the same read.
            refuse_writes(&w.alice, 2);
            s.app.receive(None).await.unwrap();
            assert_eq!(kept(&s.app, "se/").await.len(), 1);
            // For the next read to end at.
            inject_details(&w, &to, [7; 32], january());
        }
        moves(&w, &mut s.mover, Side::Payer, &request, january(), true).await;
        let target = Side::Payer.target(&period_natural(&request, january()));
        let record = s.app.app().record_key(&target).unwrap();
        let writes = w.record_writes(&w.alice, &record);
        w.alice.dispatch().drop_record(&record).unwrap();
        let calls = WaitingCalls::default();
        let call = calls.add();
        Box::pin(s.app.receive_until_called(&calls)).await.unwrap();
        assert_eq!(w.record_writes(&w.alice, &record), writes, "{stored}");
        // Until it reads the note, it shows nothing of January and pays nothing.
        let shown = as_listed(&s.app, &request).await;
        assert!(shown.periods.is_empty(), "{stored}: {shown:?}");
        let paid = by_user(&mut s.app, &request, january(), PayOptions::default()).await;
        assert!(paid.is_err(), "{stored}: {paid:?}");
        drop(call);
        for _ in 0..2 {
            s.app.receive(None).await.unwrap();
        }
        assert_eq!(w.record_writes(&w.alice, &record), writes, "{stored}");
        assert!(kept(&s.app, "se/").await.is_empty(), "{stored}");
        let shown = as_listed(&s.app, &request).await;
        assert!(is_noted(&shown.periods, january()), "{stored}: {shown:?}");
        let paid = by_user(&mut s.app, &request, january(), PayOptions::default()).await;
        assert!(already_paid(&paid), "{stored}: {paid:?}");
        let paid = by_policy(&mut s.app, &request, january()).await;
        assert!(already_paid(&paid), "{stored}: {paid:?}");
        assert_eq!(executions(&w), 0);
    }
}

/// Without a note, a proof of a period whose delete the app read waits for its user, however
/// often the app reads the request's record again.
#[tokio::test]
async fn test_paid_periods_proof_over_a_delete_without_a_note_waits_for_the_user() {
    let mut s = ahead(Side::Payee).await;
    let request = s.request;
    moves(&s.w, &mut s.mover, Side::Payee, &request, january(), false).await;
    let body = period_proof(&s.w, s.mover.app_id(), january()).await;
    let (kind, to) = ("paykit.payment_proof", [s.app.app_id()]);
    let refs = vec![request.request_hash];
    let w = &s.w;
    w.inject(&w.alice, "wallet", &w.bob, &to, kind, refs, body);
    for _ in 0..3 {
        s.app.receive(None).await.unwrap();
        assert_eq!(kept(&s.app, "pr/").await.len(), 1);
    }
    let shown = s.app.payee_activity().await.unwrap();
    assert!(!shown[0].periods[0].credited, "{shown:?}");
    credited_by_hand(&mut s.app, &shown[0].periods[0].record).await;
    assert!(paid_twice(&s.app).await.is_empty());
}

/// Its user credits a proof the app kept over the delete, before the app read the note.
#[tokio::test]
async fn test_paid_periods_credit_by_hand_reads_the_note_first() {
    let mut s = ahead(Side::Payee).await;
    let request = s.request;
    moves(&s.w, &mut s.mover, Side::Payee, &request, january(), false).await;
    let body = period_proof(&s.w, s.mover.app_id(), january()).await;
    let (kind, to) = ("paykit.payment_proof", [s.app.app_id()]);
    let refs = vec![request.request_hash];
    let w = Arc::clone(&s.w);
    w.inject(&w.alice, "wallet", &w.bob, &to, kind, refs, body);
    s.app.receive(None).await.unwrap();
    let record = s.app.payee_activity().await.unwrap()[0].periods[0].record;
    notes(&mut s.mover, Side::Payee, &request, &[january()]).await;
    let seen = ReceiptDetails::new().with_maybe_credited_confirmed(UserConfirmed::new());
    let receipt = s.app.confirm_payment_with(&record, seen).await.unwrap();
    assert!(receipt.is_none(), "{receipt:?}");
    s.app.receive(None).await.unwrap();
    assert!(kept(&s.app, "pr/").await.is_empty());
    let shown = s.app.payee_activity().await.unwrap();
    assert!(is_noted(&shown[0].periods, january()), "{shown:?}");
}

/// The same where the shop's own copy holds the proof, and the app that moved the record credited
/// it: the shop's user isn't asked, and isn't told of a second payment. Without a note, nobody
/// knows.
#[tokio::test]
async fn test_paid_periods_proof_in_a_copy_over_a_delete_reads_the_note_first() {
    for noted in [true, false] {
        let mut s = ahead(Side::Payee).await;
        let request = s.request;
        let body = period_proof(&s.w, s.mover.app_id(), january()).await;
        let (kind, to) = ("paykit.payment_proof", [s.app.app_id()]);
        let refs = vec![request.request_hash];
        let w = &s.w;
        w.inject(&w.alice, "wallet", &w.bob, &to, kind, refs, body);
        s.app.receive(None).await.unwrap();
        let shown = s.app.payee_activity().await.unwrap();
        let record = shown[0].periods[0].record;
        if noted {
            s.mover.receive(None).await.unwrap();
            let credited = s.mover.confirm_payment(&record).await.unwrap();
            assert!(credited.is_some());
        }
        moves(&s.w, &mut s.mover, Side::Payee, &request, january(), noted).await;
        let period = Side::Payee.target(&period_natural(&request, january()));
        s.app.app_mut().read_record(&period).await.unwrap();
        let held = s.app.app().shared_record(&record).await.unwrap().unwrap();
        assert!(held.deleted && held.content.value().is_some(), "{held:?}");
        let checked = [
            s.app.verify_payment(&record).await.map(|at| at.is_some()),
            s.app.confirm_payment(&record).await.map(|r| r.is_some()),
        ];
        for checked in checked {
            match noted {
                true => assert!(!checked.unwrap()),
                false => assert_eq!(
                    checked.unwrap_err().refusal(),
                    Some(&Refusal::MaybeCredited)
                ),
            }
        }
        assert!(paid_twice(&s.app).await.is_empty());
    }
}

/// A note written once the attempt is made stops the handoff.
#[tokio::test]
async fn test_paid_periods_note_written_before_the_handoff_stops_it() {
    for noted in [true, false] {
        let w = Arc::new(World::new());
        let (phone, _shop, request, _) = on_day_75(&w, false, false).await;
        let stages = Arc::new(StageStore::default());
        let pays = AppScopes::new().pay().build().unwrap();
        let mut wallet = w
            .join_with(&w.alice, "tablet", pays, day_window(), stages.clone())
            .await;
        finish_listing(&mut wallet).await;
        let mut phone = phone;
        stages.on_stage("attempted", move || {
            aside(move || async move {
                phone.receive(None).await.unwrap();
                if noted {
                    notes(&mut phone, Side::Payer, &request, &[february()]).await;
                }
            });
        });
        let paid = by_user(&mut wallet, &request, february(), PayOptions::default()).await;
        assert_eq!(is_paid(&paid), !noted, "{paid:?}");
        for _ in 0..2 {
            wallet.receive(None).await.unwrap();
            wallet.resume_payments().await.unwrap();
        }
        assert_eq!(executions(&w), u64::from(!noted), "{paid:?}");
    }
}

/// The lost install handed February off, and nothing of it is here once it is found paid: over
/// the note its app writes no record of it, and without one it does, as the record never moved.
#[tokio::test]
async fn test_paid_periods_own_payment_found_paid_goes_by_the_note() {
    for noted in [true, false] {
        let w = World::new();
        let (mut wallet, _shop, request, _) = on_day_75(&w, true, false).await;
        w.rail.next(Behaviour::Hang);
        let paid = by_user(&mut wallet, &request, february(), PayOptions::default()).await;
        let Ok(PayOutcome::Pending { attempt_id, .. }) = paid else {
            panic!("{paid:?}");
        };
        let target = Side::Payer.target(&period_natural(&request, february()));
        let record = wallet.app().record_key(&target).unwrap();
        let backup = wallet.backup().await.unwrap();
        if noted {
            notes(&mut wallet, Side::Payer, &request, &[february()]).await;
        }
        drop(wallet);
        w.alice.dispatch().drop_record(&record).unwrap();
        w.clock.advance_ms(MOVED_AFTER_MS);
        w.rail.settle(&attempt_id, true);
        let mut wallet = restored(&w, &backup).await;
        reconcile_listed(&mut wallet).await;
        wallet.finish_restore().await.unwrap();
        wallet.resume_payments().await.unwrap();
        let payment = wallet.payments().await.unwrap().remove(0);
        assert_eq!(payment.stage, Stage::Finished);
        assert!(payment.paid_by_method);
        assert_eq!(w.alice.dispatch().record(&record).is_some(), !noted);
        let held = period_record(&w, &wallet, &request, february()).await;
        assert_eq!(held.is_some_and(|held| held.shows_paid()), !noted);
        let shown = as_listed(&wallet, &request).await;
        assert!(of(&shown.periods, february()).unwrap().paid, "{shown:?}");
        let again = by_user(&mut wallet, &request, february(), PayOptions::default()).await;
        assert!(already_paid(&again), "{again:?}");
        assert_eq!(executions(&w), 1);
    }
}
