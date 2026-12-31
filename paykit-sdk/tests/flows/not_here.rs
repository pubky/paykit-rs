//! A record that isn't at the Dispatch in an account whose finished payments were moved to the
//! Homeserver (Paykit spec 6.1, "Not here"; Paykit wire 5.11). Its old payments are never made
//! automatically, and by hand over the doubt that they may already be paid, unless a deadline
//! shows that their record never moved; its payee opens no second record of an old Billing Period or of a
//! credited payment. An account that moved none goes on as ever, but for an old request that nothing
//! shows to be new: its user pays it, with no doubt.

use paykit_lib::bodies::PaymentDeadline;
use paykit_lib::collections::Collection;
use paykit_lib::derive::natural_key;
use paykit_lib::history::MOVED_AFTER_MS;
use paykit_lib::periods::PeriodRef;
use paykit_lib::records::{ActivityRecord, ActivitySide};
use paykit_sdk::{
    AppScopes, PayOptions, PayOutcome, Paykit, PaykitError, Refusal, RequestDraft, RequestRef,
    RequestStatus, Stage,
};
use pubky_dispatch_client::app::{Collection as DispatchCollection, RecordTarget};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::testing::{Fault, START_MS};
use pubky_dispatch_core::enc::b64;
use pubky_dispatch_core::message::MessagePlaintext;
use pubky_dispatch_core::records::DAY_MS;

use crate::allowances::write_record;
use crate::common::{
    as_listed, draft, list_version, reconcile_listed, refuse_writes, FinishRestore, World,
};
use crate::over_a_delete::{credited_by_hand, written_and_deleted};
use crate::paid_after_failure::{handed_off_with, undated};
use crate::period_payments::{
    by_policy, by_user, details, february, january, march, monthly, period_natural, period_record,
    request_record, subscribed_to, write_payer_record,
};
use crate::periods::period_proof;
use crate::provider_loss::{declare_loss, doubt_of, executions, follow_loss, restored};

mod after_loss;

pub(crate) use after_loss::comes;

/// Write the history record of `app`'s side `history`, as the own app that moved a record does.
pub(crate) async fn moved_some(app: &mut Paykit, history: Collection) {
    let target = RecordTarget::new(
        DispatchCollection::new(history.name(), history.fixed_policy()),
        &natural_key::history(&app.identity()),
    );
    let index = b64(&[7; 32]);
    let value = serde_json::json!({ "v": 1, "index": index });
    Box::pin(write_record(
        app,
        &target,
        Some(value.to_string().as_bytes()),
    ))
    .await;
}

/// Bob's request of `draft` to alice, without an end, signed now by his shop and not
/// delivered.
pub(crate) fn signed(w: &World, draft: RequestDraft) -> (MessagePlaintext, RequestRef) {
    let body = paykit_lib::bodies::PaymentRequest {
        amount: draft.amount,
        payment_reference: draft.payment_reference,
        proposal_expires_at: None,
        payment_deadline: draft.payment_deadline_ms.map(PaymentDeadline::At),
        recurrence: draft.recurrence,
        destination: draft.destination,
        per_period_endpoints: false,
        label: None,
        accepted_payment_endpoint_identifiers: None,
        conversion: None,
        metadata: None,
    };
    let plaintext = w.sign_as(
        &w.bob,
        "shop",
        &w.alice,
        "paykit.payment_request",
        Vec::new(),
        body.to_body().unwrap(),
    );
    let request = RequestRef {
        payee: w.bob_id(),
        request_hash: paykit_lib::derive::message_hash(plaintext.json()),
    };
    (plaintext, request)
}

/// Alice's wallet and bob's shop, and his request of `draft`, which her inbox accepts only
/// `after_ms` later, as a copy sent again; `moved` whether records of hers were moved. The
/// wallet hasn't read it.
pub(crate) async fn sent_again(
    w: &World,
    draft: RequestDraft,
    after_ms: u64,
    moved: bool,
) -> (Paykit, Paykit, RequestRef) {
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    if moved {
        moved_some(&mut wallet, Collection::PayerHistory).await;
    }
    let (plaintext, request) = signed(w, draft);
    w.clock.advance_ms(after_ms);
    w.deliver(&w.bob, "shop", &w.alice, &[wallet.app_id()], &plaintext);
    (wallet, shop, request)
}

/// The one-time draft these tests request.
pub(crate) fn one_time(w: &World) -> RequestDraft {
    draft("1", w.clock.now_ms())
}

pub(crate) type Paid = paykit_sdk::Result<PayOutcome>;

pub(crate) async fn pay(wallet: &mut Paykit, request: &RequestRef, options: PayOptions) -> Paid {
    Box::pin(wallet.pay_request(request, options)).await.outcome
}

pub(crate) fn is_paid(paid: &Paid) -> bool {
    matches!(paid, Ok(PayOutcome::Paid { .. }))
}

/// The doubt that the record of what alice pays was moved with a payment in it, and nothing
/// else, which `paid` was refused for.
pub(crate) fn moved_doubt(paid: &Paid) -> PayOptions {
    let doubt = doubt_of(paid);
    let mut others = doubt.clone();
    others.may_be_moved = false;
    assert!(doubt.may_be_moved && !others.doubtful(), "{doubt:?}");
    PayOptions::default().with_may_be_paid_confirmed(doubt)
}

#[tokio::test]
async fn test_not_here_old_request_is_paid_only_by_hand_over_the_doubt() {
    // Where nothing was moved the date alone decides who pays it, and there is no doubt.
    for (moved, after_ms) in [
        (true, MOVED_AFTER_MS),
        (true, MOVED_AFTER_MS - 1),
        (false, MOVED_AFTER_MS),
        (false, MOVED_AFTER_MS - 1),
    ] {
        let w = World::new();
        let (mut wallet, _shop, request) = sent_again(&w, one_time(&w), after_ms, moved).await;
        wallet.receive(None).await.unwrap();
        let shown = as_listed(&wallet, &request).await;
        let old = after_ms == MOVED_AFTER_MS;
        assert_eq!(shown.manual_only, old, "{moved} {after_ms}");
        let doubtful = moved && old;
        let mut paid = pay(&mut wallet, &request, PayOptions::default()).await;
        if doubtful {
            assert_eq!(shown.status, RequestStatus::MayBePaid);
            paid = pay(&mut wallet, &request, moved_doubt(&paid)).await;
        } else {
            assert_eq!(shown.status, RequestStatus::Open, "{moved} {after_ms}");
        }
        assert!(is_paid(&paid), "{moved} {after_ms}: {paid:?}");
        let shown = as_listed(&wallet, &request).await;
        assert_eq!(shown.status, RequestStatus::Paid);
    }
}

#[tokio::test]
async fn test_not_here_old_request_with_a_deadline_is_left_to_its_claim() {
    // No record moves before 30 days after its deadline. So the user pays it with no warning
    // while it can be paid, and it is shown as expired until its record may have been moved.
    for pays in [true, false] {
        let w = World::new();
        let deadline = w.clock.now_ms() + 2 * MOVED_AFTER_MS;
        // An attempt still goes in the last millisecond before it.
        let draft = one_time(&w).with_payment_deadline_ms(deadline - 1);
        let (mut wallet, _shop, request) = sent_again(&w, draft, MOVED_AFTER_MS, true).await;
        wallet.receive(None).await.unwrap();
        let shown = as_listed(&wallet, &request).await;
        assert_eq!(shown.status, RequestStatus::Open);
        assert!(shown.manual_only);
        if pays {
            let paid = pay(&mut wallet, &request, PayOptions::default()).await;
            assert!(is_paid(&paid), "{paid:?}");
            continue;
        }
        for (late, status) in [
            (MOVED_AFTER_MS - 1, RequestStatus::Expired),
            (MOVED_AFTER_MS, RequestStatus::MayBePaid),
        ] {
            w.clock.set_ms(deadline + late);
            wallet.receive(None).await.unwrap();
            assert_eq!(as_listed(&wallet, &request).await.status, status);
            let refused = pay(&mut wallet, &request, PayOptions::default()).await;
            let refused = refused.as_ref().err().and_then(PaykitError::refusal);
            assert_eq!(refused, Some(&Refusal::DeadlinePassed));
        }
    }
}

#[tokio::test]
async fn test_not_here_a_request_that_grew_old_here_is_paid_as_ever() {
    // Read in time, so its record was there from the start, whatever was moved since. With
    // `manual_only` it could as well have been opened over the place of a moved one.
    for manual_only in [false, true] {
        let w = World::new();
        let (mut wallet, _shop, request) = sent_again(&w, one_time(&w), 0, true).await;
        wallet.receive(None).await.unwrap();
        if manual_only {
            let mut record = request_record(&w, &wallet, &request).await;
            record.manual_only = true;
            let natural = natural_key::request_record(&request.payee, &request.request_hash);
            write_payer_record(&mut wallet, &natural, &record).await;
        }
        let shown = as_listed(&wallet, &request).await;
        assert_eq!(shown.status, RequestStatus::Open);
        w.clock.advance_ms(MOVED_AFTER_MS);
        let shown = as_listed(&wallet, &request).await;
        let mut paid = pay(&mut wallet, &request, PayOptions::default()).await;
        if manual_only {
            assert_eq!(shown.status, RequestStatus::MayBePaid);
            paid = pay(&mut wallet, &request, moved_doubt(&paid)).await;
        } else {
            assert_eq!(shown.status, RequestStatus::Open);
        }
        assert!(is_paid(&paid), "{manual_only}: {paid:?}");
    }
}

#[tokio::test]
async fn test_not_here_old_request_paid_before_is_refused_by_its_claim() {
    // Another own app paid the request, and its record is gone from the Dispatch, also without a
    // history record that says so. The copy sent again opens a new record, never for an automatic
    // payment, and the claim still says that it was paid.
    for moved in [true, false] {
        let w = World::new();
        let mut phone = w.wallet("phone").await;
        let mut shop = w.shop().await;
        shop.app_mut().invite(&w.alice_id()).await.unwrap();
        let (plaintext, request) = signed(&w, one_time(&w));
        w.deliver(&w.bob, "shop", &w.alice, &[phone.app_id()], &plaintext);
        phone.receive(None).await.unwrap();
        let paid = pay(&mut phone, &request, PayOptions::default()).await;
        assert!(is_paid(&paid), "{paid:?}");
        let record = as_listed(&phone, &request).await.record;
        w.alice.dispatch().drop_record(&record).unwrap();
        w.clock.advance_ms(MOVED_AFTER_MS);
        let mut wallet = w.wallet("wallet").await;
        if moved {
            moved_some(&mut wallet, Collection::PayerHistory).await;
        }
        w.deliver(&w.bob, "shop", &w.alice, &[wallet.app_id()], &plaintext);
        wallet.receive(None).await.unwrap();
        assert!(as_listed(&wallet, &request).await.manual_only, "{moved}");
        let refused = pay(&mut wallet, &request, PayOptions::default()).await;
        let refused = refused.as_ref().err().and_then(PaykitError::refusal);
        assert_eq!(refused, Some(&Refusal::AlreadyPaid), "{moved}");
        assert_eq!(executions(&w), 1);
    }
}

#[tokio::test]
async fn test_not_here_old_request_written_later_is_paid_only_by_hand() {
    // Its first read can't write the record, so it is stored and written by a later one: shown
    // the same before, and opened with the same mark, also where it came in time. The app's
    // cursor has passed it by then.
    for (moved, in_time) in [(true, false), (true, true), (false, false), (false, true)] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        shop.app_mut().invite(&w.alice_id()).await.unwrap();
        if moved {
            moved_some(&mut wallet, Collection::PayerHistory).await;
        }
        let (plaintext, request) = signed(&w, one_time(&w));
        w.clock.advance_ms(MOVED_AFTER_MS - 1);
        wallet.receive(None).await.unwrap();
        // A receive key a day old is replaced once it opened an envelope: before the refused
        // writes here, not among them.
        wallet.app_mut().rotate().await.unwrap();
        w.clock.advance_ms(u64::from(!in_time));
        w.deliver(&w.bob, "shop", &w.alice, &[wallet.app_id()], &plaintext);
        w.clock.advance_ms(u64::from(in_time));
        refuse_writes(&w.alice, 2);
        wallet.receive(None).await.unwrap();
        let shown = as_listed(&wallet, &request).await;
        assert_eq!(shown.status, RequestStatus::Unrecorded);
        assert!(shown.manual_only, "{moved} {in_time}");
        wallet.receive(None).await.unwrap();
        let shown = as_listed(&wallet, &request).await;
        assert_eq!(shown.status == RequestStatus::MayBePaid, moved);
        let record = request_record(&w, &wallet, &request).await;
        assert!(record.manual_only, "{moved} {in_time}");
    }
}

#[tokio::test]
async fn test_not_here_request_read_late_is_paid_as_ever() {
    // It came a millisecond before it was old, and the app reads it a month later, on day 62,
    // in March: had another app moved its record, the delete would still be there.
    for moved in [true, false] {
        let w = World::new();
        let in_time = MOVED_AFTER_MS - 1;
        let (mut wallet, _shop, request) = sent_again(&w, monthly(), in_time, moved).await;
        w.clock.advance_ms(32 * DAY_MS + 1);
        wallet.receive(None).await.unwrap();
        assert!(!as_listed(&wallet, &request).await.manual_only, "{moved}");
        wallet.accept_subscription(&request).await.unwrap();
        let paid = by_policy(&mut wallet, &request, march()).await;
        assert!(is_paid(&paid), "{moved}: {paid:?}");
    }
}

#[tokio::test]
async fn test_not_here_subscription_goes_on_when_its_request_comes_again() {
    // Its record is here, so the age of the copy sent again changes nothing: neither at the wallet
    // that accepted it, nor at a phone that joined only now.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    let (plaintext, request) = signed(&w, monthly());
    w.deliver(&w.bob, "shop", &w.alice, &[wallet.app_id()], &plaintext);
    wallet.receive(None).await.unwrap();
    wallet.accept_subscription(&request).await.unwrap();
    w.clock.advance_ms(MOVED_AFTER_MS);
    let mut phone = w.wallet("phone").await;
    let apps = [wallet.app_id(), phone.app_id()];
    w.deliver(&w.bob, "shop", &w.alice, &apps, &plaintext);
    for (app, period) in [(&mut wallet, february()), (&mut phone, march())] {
        w.clock.set_ms(w.clock.now_ms().max(period.starts_at));
        app.receive(None).await.unwrap();
        assert!(!as_listed(app, &request).await.manual_only);
        let paid = by_policy(app, &request, period).await;
        assert!(is_paid(&paid), "{paid:?}");
    }
    assert_eq!(executions(&w), 2);
}

#[tokio::test]
async fn test_not_here_own_payment_found_paid_after_a_restore_is_not_written() {
    // The lost install handed the payment off. Its record moved before the restore, which
    // finds neither the record nor its delete.
    for moved in [true, false] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        if moved {
            moved_some(&mut wallet, Collection::PayerHistory).await;
        }
        let (request, attempt) = handed_off_with(&w, &mut wallet, &mut shop, undated()).await;
        let record = as_listed(&wallet, &request).await.record;
        let backup = wallet.backup().await.unwrap();
        drop(wallet);
        w.alice.dispatch().drop_record(&record).unwrap();
        w.clock.advance_ms(MOVED_AFTER_MS);
        w.rail.settle(&attempt, true);
        let mut wallet = restored(&w, &backup).await;
        reconcile_listed(&mut wallet).await;
        wallet.finish_restore().await.unwrap();
        wallet.resume_payments().await.unwrap();
        let payment = wallet.payments().await.unwrap().remove(0);
        assert_eq!(payment.stage, Stage::Finished);
        assert!(payment.paid_by_method);
        assert_eq!(w.alice.dispatch().record(&record).is_some(), !moved);
        assert_eq!(executions(&w), 1);
    }
}

#[tokio::test]
async fn test_not_here_own_payment_found_paid_without_its_claim_stays_kept() {
    // The provider loss took the claim, and the record isn't here either. The restored install
    // alone knows of the payment, so it keeps it with its proof, also past the deadline and
    // the 30 days after it, when a finished payment goes otherwise.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut laptop = w.wallet("laptop").await;
    let mut shop = w.shop().await;
    let deadline = w.clock.now_ms() + DAY_MS;
    let dated = undated().with_payment_deadline_ms(deadline);
    let (request, attempt) = handed_off_with(&w, &mut wallet, &mut shop, dated).await;
    let record = as_listed(&wallet, &request).await.record;
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    w.clock.advance_ms(MOVED_AFTER_MS + 2 * DAY_MS);
    let service = declare_loss(&w);
    follow_loss(&mut laptop).await;
    moved_some(&mut laptop, Collection::PayerHistory).await;
    w.rail.settle(&attempt, true);
    let mut wallet = restored(&w, &backup).await;
    follow_loss(&mut wallet).await;
    wallet.receive(None).await.unwrap();
    let claim = wallet.app_mut().read_claim(&obligation).await.unwrap();
    assert!(claim.is_none(), "{claim:?}");
    for _ in 0..2 {
        wallet.resume_payments().await.unwrap();
        let mut payments = wallet.payments().await.unwrap();
        assert_eq!(payments.len(), 1, "{payments:?}");
        let payment = payments.remove(0);
        assert_eq!(payment.stage, Stage::Finished);
        assert!(payment.paid_by_method);
    }
    assert!(service.record(&record).is_none());
    let claim = wallet.app_mut().read_claim(&obligation).await.unwrap();
    assert!(claim.is_none(), "{claim:?}");
    assert_eq!(executions(&w), 1);
}

#[tokio::test]
async fn test_not_here_old_subscription_is_never_paid_automatically() {
    // Where nothing was moved its user pays with no doubt.
    for moved in [true, false] {
        let w = World::new();
        // Accepted on day 32, in February.
        let after_ms = MOVED_AFTER_MS + 2 * DAY_MS;
        let (mut wallet, _shop, request) = sent_again(&w, monthly(), after_ms, moved).await;
        wallet.receive(None).await.unwrap();
        let shown = as_listed(&wallet, &request).await;
        assert_eq!(shown.status, RequestStatus::Open);
        wallet.accept_subscription(&request).await.unwrap();
        let shown = as_listed(&wallet, &request).await;
        assert_eq!(shown.status, RequestStatus::Subscribed);
        for period in [february(), march()] {
            w.clock.set_ms(w.clock.now_ms().max(period.starts_at));
            wallet.receive(None).await.unwrap();
            let paid = by_policy(&mut wallet, &request, period).await;
            let refused = paid.as_ref().err().and_then(PaykitError::refusal);
            assert!(matches!(refused, Some(Refusal::ManualOnly)), "{paid:?}");
            let mut paid = by_user(&mut wallet, &request, period, PayOptions::default()).await;
            if moved {
                // A cancellation of it may have been moved: its user is told before each payment.
                let over = moved_doubt(&paid);
                paid = by_user(&mut wallet, &request, period, over).await;
            }
            assert!(is_paid(&paid), "{moved}: {paid:?}");
        }
        assert_eq!(executions(&w), 2);
    }
}

#[tokio::test]
async fn test_not_here_subscription_paid_only_by_hand_puts_each_period_in_doubt() {
    // Whether records of the payer's were moved, until which day the subscription could be
    // accepted, and whether a cancellation of it may have been moved by day 75.
    for (moved, open_until, doubtful) in [(true, 1, true), (true, 60, false), (false, 1, false)] {
        let w = World::new();
        let draft = monthly().with_proposal_expires_at_ms(START_MS + open_until * DAY_MS);
        let (mut wallet, _shop, request, _) = on_day_75_of(&w, draft, moved, false).await;
        paid_by_hand_only(&w, &mut wallet, &request, &[february()]).await;
        let shown = as_listed(&wallet, &request).await;
        assert_eq!(shown.status, RequestStatus::Subscribed);
        let maybe = shown.periods.iter().any(|period| period.may_be_paid);
        assert_eq!(maybe, doubtful, "{moved} {open_until}");
        // February isn't old itself.
        let mut paid = by_user(&mut wallet, &request, february(), PayOptions::default()).await;
        if doubtful {
            let over = moved_doubt(&paid);
            paid = by_user(&mut wallet, &request, february(), over).await;
        }
        assert!(is_paid(&paid), "{moved} {open_until}: {paid:?}");
    }
}

/// The record of alice's subscription as an own app wrote it that couldn't tell what was moved,
/// with `attempted` periods.
async fn paid_by_hand_only(
    w: &World,
    wallet: &mut Paykit,
    request: &RequestRef,
    attempted: &[PeriodRef],
) {
    let mut record = request_record(w, wallet, request).await;
    record.manual_only = true;
    record.attempted_periods = attempted.iter().map(PeriodRef::start_secs).collect();
    let natural = natural_key::request_record(&request.payee, &request.request_hash);
    write_payer_record(wallet, &natural, &record).await;
}

/// Alice's subscription of day 0, on day 75, in March: January's date is more than 30 days
/// back, February's 16. `payer` and `payee`: whether records of that side were moved.
pub(crate) async fn on_day_75(
    w: &World,
    payer: bool,
    payee: bool,
) -> (Paykit, Paykit, RequestRef, [u8; 32]) {
    on_day_75_of(w, monthly(), payer, payee).await
}

/// [`on_day_75`] for the subscription of `draft`.
async fn on_day_75_of(
    w: &World,
    draft: RequestDraft,
    payer: bool,
    payee: bool,
) -> (Paykit, Paykit, RequestRef, [u8; 32]) {
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let (request, sale) = subscribed_to(w, &mut shop, &mut wallet, draft).await;
    if payer {
        moved_some(&mut wallet, Collection::PayerHistory).await;
    }
    if payee {
        moved_some(&mut shop, Collection::PayeeHistory).await;
    }
    w.clock.advance_ms(75 * DAY_MS);
    wallet.receive(None).await.unwrap();
    shop.receive(None).await.unwrap();
    (wallet, shop, request, sale)
}

#[tokio::test]
async fn test_not_here_later_periods_are_paid_as_ever() {
    // The age of the subscription's request decides nothing for a period.
    let w = World::new();
    let (mut wallet, _shop, request, _) = on_day_75(&w, true, false).await;
    let paid = by_policy(&mut wallet, &request, march()).await;
    assert!(is_paid(&paid), "{paid:?}");
    let paid = by_user(&mut wallet, &request, february(), PayOptions::default()).await;
    assert!(is_paid(&paid), "{paid:?}");
}

#[tokio::test]
async fn test_not_here_history_record_is_read_again_only_for_an_old_period() {
    // The wallet reads the period's record ahead of its feed, so the history record may have
    // come since the wallet last heard of it. One more read of that one tells. A period that isn't
    // old needs none, nor does one whose request's record decides.
    for moved in [false, true] {
        let w = World::new();
        let mut phone = w.wallet("phone").await;
        let draft = monthly().with_proposal_expires_at_ms(START_MS + 60 * DAY_MS);
        let (mut wallet, _shop, request, _) = on_day_75_of(&w, draft, false, false).await;
        paid_by_hand_only(&w, &mut wallet, &request, &[]).await;
        if moved {
            phone.receive(None).await.unwrap();
            moved_some(&mut phone, Collection::PayerHistory).await;
        }
        for (period, old) in [(february(), false), (january(), true)] {
            let from = w.router.log().len();
            let mut paid = by_user(&mut wallet, &request, period, PayOptions::default()).await;
            assert_eq!(payer_reads(&w, &wallet, from), usize::from(old), "{moved}");
            if moved && old {
                // Nothing has come since, so the payment over the doubt asks no more.
                let over = moved_doubt(&paid);
                let from = w.router.log().len();
                paid = by_user(&mut wallet, &request, january(), over).await;
                assert_eq!(payer_reads(&w, &wallet, from), 0);
            }
            assert!(is_paid(&paid), "{moved} {old}: {paid:?}");
        }
    }
}

/// How often `app` asked for the history record `history` of its identity since line `from` of the
/// log.
fn history_reads(w: &World, app: &Paykit, history: Collection, from: usize) -> usize {
    let key = history_key(app, history);
    let log = w.router.log().split_off(from);
    let read = |line: &&String| line.starts_with("GET") && line.contains(&key);
    log.iter().filter(read).count()
}

/// [`history_reads`] of the history of alice's payments.
fn payer_reads(w: &World, wallet: &Paykit, from: usize) -> usize {
    history_reads(w, wallet, Collection::PayerHistory, from)
}

/// The key of the history record `history` of `app`'s identity, as a request names it.
fn history_key(app: &Paykit, history: Collection) -> String {
    let target = RecordTarget::new(
        DispatchCollection::new(history.name(), history.fixed_policy()),
        &natural_key::history(&app.identity()),
    );
    b64(&app.app().record_key(&target).unwrap())
}

#[tokio::test]
async fn test_not_here_old_period_stays_in_doubt_while_the_history_record_is_not_answered() {
    // Nothing was ever moved, but the wallet can't know: its user decides, and each payment asks
    // once. Another own app attempted January.
    let w = World::new();
    let (mut wallet, _shop, request, _) = on_day_75(&w, false, false).await;
    paid_by_hand_only(&w, &mut wallet, &request, &[january()]).await;
    assert!(as_listed(&wallet, &request).await.periods.is_empty());
    // More than the three payments below ask for.
    for _ in 0..4 {
        w.alice.dispatch().fail_next(Fault::Unanswered {
            path: history_key(&wallet, Collection::PayerHistory),
            after: 0,
        });
    }
    let paid = by_policy(&mut wallet, &request, january()).await;
    assert!(paid.is_err(), "{paid:?}");
    let from = w.router.log().len();
    let refused = by_user(&mut wallet, &request, january(), PayOptions::default()).await;
    assert_eq!(payer_reads(&w, &wallet, from), 1);
    // The list shows the doubt that the payment has.
    let shown = as_listed(&wallet, &request).await.periods;
    assert!(
        matches!(&shown[..], [period] if period.may_be_paid),
        "{shown:?}"
    );
    let from = w.router.log().len();
    let paid = by_user(&mut wallet, &request, january(), moved_doubt(&refused)).await;
    assert_eq!(payer_reads(&w, &wallet, from), 1);
    assert!(is_paid(&paid), "{paid:?}");
}

#[tokio::test]
async fn test_not_here_old_period_its_request_does_not_note_is_in_no_doubt() {
    // Another own app attempted January, whose record isn't here. Had it been paid and moved, the
    // request's record would note it.
    for moved in [true, false] {
        let w = World::new();
        let (mut wallet, _shop, request, _) = on_day_75(&w, moved, false).await;
        let mut record = request_record(&w, &wallet, &request).await;
        record.attempted_periods = vec![january().start_secs()];
        let natural = natural_key::request_record(&request.payee, &request.request_hash);
        write_payer_record(&mut wallet, &natural, &record).await;
        assert!(as_listed(&wallet, &request).await.periods.is_empty());
        let from = w.router.log().len();
        let paid = by_user(&mut wallet, &request, january(), PayOptions::default()).await;
        assert_eq!(payer_reads(&w, &wallet, from), 0);
        assert!(is_paid(&paid), "{moved}: {paid:?}");
    }
}

#[tokio::test]
async fn test_not_here_details_of_an_old_period_open_it_for_payment_by_hand() {
    // Whether the read of the details writes the record, or a later one does.
    for (moved, later) in [(true, false), (true, true), (false, false), (false, true)] {
        let w = World::new();
        let (mut wallet, mut shop, request, sale) = on_day_75(&w, moved, false).await;
        let until = w.clock.now_ms() + DAY_MS;
        let details = details(january(), "lnbc1january", until);
        shop.send_period_details(&sale, details).await.unwrap();
        if later {
            refuse_writes(&w.alice, 2);
            wallet.receive(None).await.unwrap();
            let record = period_record(&w, &wallet, &request, january()).await;
            assert!(record.is_none(), "{moved}");
        }
        wallet.receive(None).await.unwrap();
        let record = period_record(&w, &wallet, &request, january()).await;
        assert!(record.unwrap().manual_only, "{moved} {later}");
        // The request's record doesn't note it, so there is no doubt to pay it over.
        let paid = by_user(&mut wallet, &request, january(), PayOptions::default()).await;
        assert!(is_paid(&paid), "{paid:?}");
    }
}

#[tokio::test]
async fn test_not_here_payee_sends_details_of_an_old_period_its_request_does_not_note() {
    // Had January been paid and moved, the request's record would note it: nothing else is asked.
    for moved in [false, true] {
        let w = World::new();
        let (_wallet, mut shop, _, sale) = on_day_75(&w, false, moved).await;
        let until = w.clock.now_ms() + DAY_MS;
        let from = w.router.log().len();
        shop.send_period_details(&sale, details(january(), "lnbc1january", until))
            .await
            .unwrap();
        assert_eq!(history_reads(&w, &shop, Collection::PayeeHistory, from), 0);
    }
}

/// How many Billing Periods `shop` shows of its one subscription, and how many proofs it keeps
/// before their record.
async fn periods_and_kept(shop: &Paykit) -> (usize, usize) {
    let shown = shop.payee_activity().await.unwrap();
    let kept = crate::stored::kept(shop, "pr/").await;
    (shown[0].periods.len(), kept.len())
}

#[tokio::test]
async fn test_not_here_payee_credits_the_proof_of_an_old_period_its_request_does_not_note() {
    for moved in [true, false] {
        let w = World::new();
        let (mut wallet, mut shop, request, _) = on_day_75(&w, false, moved).await;
        let paid = by_user(&mut wallet, &request, january(), PayOptions::default()).await;
        assert!(is_paid(&paid), "{paid:?}");
        shop.receive(None).await.unwrap();
        assert_eq!(periods_and_kept(&shop).await, (1, 0), "{moved}");
        let record = shop.payee_activity().await.unwrap()[0].periods[0].record;
        assert!(shop.confirm_payment(&record).await.unwrap().is_some());
    }
}

#[tokio::test]
async fn test_not_here_payee_credits_by_hand_only_the_payers_own_valid_proof() {
    let w = World::new();
    let (_wallet, mut shop, request, _) = on_day_75(&w, false, true).await;
    // An own app deleted January's record, and no note says that it was credited.
    written_and_deleted(&w, &mut shop, &period_natural(&request, january())).await;
    let pays = AppScopes::new().pay().build().unwrap();
    let _carol = w.join(&w.carol, "wallet", pays).await;
    let body = period_proof(&w, shop.app_id(), january()).await;
    let shop_id = shop.app_id();
    let prove = |payer, details: Option<[u8; 32]>| {
        let refs = [request.request_hash].into_iter().chain(details).collect();
        let kind = "paykit.payment_proof";
        w.inject(
            payer,
            "wallet",
            &w.bob,
            &[shop_id],
            kind,
            refs,
            body.clone(),
        )
    };
    // From someone else, or naming details the shop doesn't hold.
    prove(&w.carol, None);
    prove(&w.alice, Some([7; 32]));
    shop.receive(None).await.unwrap();
    assert_eq!(periods_and_kept(&shop).await, (0, 2));
    // Of several the first one to arrive counts. Message IDs are random, so these are signed
    // first and delivered from the greatest ID down: an order by ID picks the last to arrive.
    let mut proofs: Vec<(String, MessagePlaintext)> = (0..6)
        .map(|_| {
            let refs = vec![request.request_hash];
            let kind = "paykit.payment_proof";
            let proof = w.sign_as(&w.alice, "wallet", &w.bob, kind, refs, body.clone());
            let opaque = paykit_lib::kinds::OPAQUE_MEMBERS;
            let message = pubky_dispatch_core::message::Message::parse(proof.json(), opaque);
            (message.unwrap().msg_id, proof)
        })
        .collect();
    proofs.sort_by(|(a, _), (b, _)| b.cmp(a));
    for (_, proof) in &proofs {
        w.clock.advance_ms(1);
        w.deliver(&w.alice, "wallet", &w.bob, &[shop_id], proof);
    }
    let first = proofs[0].0.clone();
    shop.receive(None).await.unwrap();
    assert_eq!(periods_and_kept(&shop).await, (1, 8));
    let record = shop.payee_activity().await.unwrap()[0].periods[0].record;
    credited_by_hand(&mut shop, &record).await;
    let held = shop.app().shared_record(&record).await.unwrap().unwrap();
    let value = held.content.value().unwrap();
    let credited = ActivityRecord::read(value, &w.bob_id(), ActivitySide::Payee).unwrap();
    assert_eq!(credited.proof.unwrap().message().msg_id, first);
}

#[tokio::test]
async fn test_not_here_payee_keeps_nothing_of_a_payment_credited_before_its_move() {
    // Records of the shop's were moved, this one was deleted and nothing else known, or neither.
    for (moved, deleted, marked) in [
        (true, false, true),
        (true, false, false),
        (false, true, true),
        (false, false, true),
    ] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let (attempt, _) = crate::waiting_proofs::alice_may_open(&w, &mut wallet, &mut shop).await;
        if moved {
            moved_some(&mut shop, Collection::PayeeHistory).await;
        }
        if deleted {
            let settlement = crate::waiting_proofs::settlement_of(&w, attempt).await;
            let endpoint = crate::common::endpoint("btc-lightning-bolt12");
            let natural = natural_key::payee_payment_record(&endpoint, &settlement);
            written_and_deleted(&w, &mut shop, &natural).await;
        }
        if marked {
            crate::waiting_proofs::mark_credited(&w, &mut shop, attempt).await;
        }
        shop.receive(None).await.unwrap();
        let opened = shop.payee_activity().await.unwrap().len();
        let nothing = marked && (moved || deleted);
        assert_eq!(opened, usize::from(!nothing), "{moved} {deleted} {marked}");
        assert!(shop.waiting_proofs().await.unwrap().is_empty());
        assert!(crate::stored::kept(&shop, "pr/").await.is_empty());
        let given_up = paykit_sdk::NoticeKind::MessageGivenUp;
        let notices = shop.notices().await.unwrap();
        assert!(notices.iter().all(|n| n.kind != given_up), "{notices:?}");
    }
}

/// Whether `wallet` holds bob's list of `shop` back, or uses it: `(held, record)`.
async fn list_held_or_placed(wallet: &Paykit, shop: &Paykit) -> (bool, bool) {
    let lists = Collection::PaymentLists;
    let target = RecordTarget::new(
        DispatchCollection::new(lists.name(), lists.fixed_policy()),
        &natural_key::payment_list(&shop.identity(), &shop.app_id()),
    );
    let key = wallet.app().record_key(&target).unwrap();
    let record = wallet.app().shared_record(&key).await.unwrap();
    let held = wallet.held_lists().await.unwrap();
    (!held.is_empty(), record.is_some())
}

#[tokio::test]
async fn test_not_here_old_list_is_held_for_a_newer_one() {
    for (moved, after_ms) in [
        (true, MOVED_AFTER_MS),
        (true, MOVED_AFTER_MS - 1),
        (false, MOVED_AFTER_MS),
    ] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        if moved {
            moved_some(&mut wallet, Collection::PayerHistory).await;
        }
        w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 1))
            .await;
        w.clock.advance_ms(after_ms);
        let held = moved && after_ms == MOVED_AFTER_MS;
        // Again at the next receive, which places a list it can.
        for _ in 0..2 {
            wallet.receive(None).await.unwrap();
            let shown = list_held_or_placed(&wallet, &shop).await;
            assert_eq!(shown, (held, !held), "{moved} {after_ms}");
        }
    }
}

#[tokio::test]
async fn test_not_here_old_list_read_after_a_listing_is_judged_once_the_feed_was_read() {
    // The wallet lists its records before it reads the list, and can't tell then whether a
    // history record comes further on in its feed.
    for moved in [false, true] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        if moved {
            moved_some(&mut wallet, Collection::PayerHistory).await;
        }
        let now = w.clock.now_ms();
        w.alice.dispatch().push_missed(1, now - 1_000, now);
        w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 1))
            .await;
        w.clock.advance_ms(MOVED_AFTER_MS);
        for _ in 0..2 {
            wallet.receive(None).await.unwrap();
        }
        let shown = list_held_or_placed(&wallet, &shop).await;
        assert_eq!(shown, (moved, !moved), "{moved}");
    }
}

#[tokio::test]
async fn test_not_here_list_that_grew_old_while_it_was_held_stays_held() {
    // Its first write was refused, so it waits for a later one.
    for (moved, after_ms) in [
        (true, MOVED_AFTER_MS),
        (true, MOVED_AFTER_MS - 1),
        (false, MOVED_AFTER_MS),
    ] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        if moved {
            moved_some(&mut wallet, Collection::PayerHistory).await;
        }
        w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 1))
            .await;
        refuse_writes(&w.alice, 2);
        wallet.receive(None).await.unwrap();
        let shown = list_held_or_placed(&wallet, &shop).await;
        assert_eq!(shown, (true, false), "{moved} {after_ms}");
        w.clock.advance_ms(after_ms);
        // Its hold goes at the receive after the one that places it.
        for _ in 0..2 {
            wallet.receive(None).await.unwrap();
        }
        let held = moved && after_ms == MOVED_AFTER_MS;
        let shown = list_held_or_placed(&wallet, &shop).await;
        assert_eq!(shown, (held, !held), "{moved} {after_ms}");
    }
}

#[tokio::test]
async fn test_not_here_old_period_opens_by_hand_while_the_history_record_may_be_missing() {
    // Entries were deleted before the wallet read them, so its copy may lack the history
    // record until it has listed the records again.
    let w = World::new();
    let (mut wallet, mut shop, request, sale) = on_day_75(&w, false, false).await;
    crate::allowances::missed_and_listing_fails(&w, &wallet);
    let until = w.clock.now_ms() + DAY_MS;
    let details = details(january(), "lnbc1january", until);
    shop.send_period_details(&sale, details).await.unwrap();
    for _ in 0..3 {
        wallet.receive(None).await.unwrap();
    }
    let record = period_record(&w, &wallet, &request, january()).await;
    assert!(record.unwrap().manual_only);
}

#[tokio::test]
async fn test_not_here_a_history_record_that_does_not_read_counts() {
    // Whatever it holds, records were moved.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let _shop = w.shop().await;
    let history = Collection::PayerHistory;
    let target = RecordTarget::new(
        DispatchCollection::new(history.name(), history.fixed_policy()),
        &natural_key::history(&w.alice_id()),
    );
    Box::pin(write_record(&mut wallet, &target, Some(b"{}"))).await;
    let (plaintext, request) = signed(&w, one_time(&w));
    w.clock.advance_ms(MOVED_AFTER_MS);
    w.deliver(&w.bob, "shop", &w.alice, &[wallet.app_id()], &plaintext);
    wallet.receive(None).await.unwrap();
    let shown = as_listed(&wallet, &request).await;
    assert!(shown.manual_only);
    assert_eq!(shown.status, RequestStatus::MayBePaid);
    let paid = pay(&mut wallet, &request, PayOptions::default()).await;
    moved_doubt(&paid);
}

#[tokio::test]
async fn test_not_here_moved_one_time_request_with_kept_stop_asks_payee_again() {
    // A one-time request whose record may have been moved receives a cancellation whose batch
    // cannot be placed yet. It shows cancelled, and because payment may already be open, a
    // `missed` item still asks the payee to send again (Paykit spec 7.2).
    let w = World::new();
    let (mut wallet, _shop, request) = sent_again(&w, one_time(&w), MOVED_AFTER_MS, true).await;
    wallet.receive(None).await.unwrap();
    assert_eq!(
        as_listed(&wallet, &request).await.status,
        RequestStatus::MayBePaid
    );
    let cancel_body = paykit_lib::bodies::RequestReply {
        reason: None,
        label: None,
    }
    .to_body()
    .unwrap();
    let cancel = w.sign_as(
        &w.bob,
        "shop",
        &w.alice,
        paykit_lib::kinds::Kind::PaymentRequestCancellation.as_str(),
        vec![request.request_hash],
        cancel_body,
    );
    w.deliver(&w.bob, "shop", &w.alice, &[wallet.app_id()], &cancel);
    crate::restore_hold::missed(&w);
    crate::one_time::refuse_batches(&w, 1);
    wallet.receive(None).await.unwrap();
    assert!(!crate::one_time::is_cancelled_in_its_record(&wallet, &request).await);
    assert_eq!(
        as_listed(&wallet, &request).await.status,
        RequestStatus::Cancelled
    );
    assert_eq!(crate::common::asked(&wallet, &w.bob_id()).await.len(), 1);
}
