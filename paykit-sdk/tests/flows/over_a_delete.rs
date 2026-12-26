//! A record that another own app deleted, as one that moved it to the Homeserver does (Paykit
//! spec 6.1). An app that holds a copy keeps it: a payer never pays on it automatically, and by
//! hand only over the doubt that it may already be paid. A message for it is kept, and nothing
//! written, since the record's file may hold more than the copy ("Joining"); a payee's user may
//! credit a kept proof by hand. An app that holds none opens a request's record again for payment
//! by hand only, whatever its date ("A request that arrives").

use std::sync::Arc;

use paykit_lib::bodies::PaymentReceipt;
use paykit_lib::collections::Collection;
use paykit_lib::derive::natural_key;
use paykit_lib::history::MOVED_AFTER_MS;
use paykit_lib::periods::PeriodRef;
use paykit_lib::records::{ActivityRecord, ActivitySide, PaymentListRecord};
use paykit_lib::{AttemptId, Body, ListVersion};
use paykit_sdk::rail::Behaviour;
use paykit_sdk::{
    AppScopes, HeldForUserReason, Notice, NoticeKind, PayOptions, PayOutcome, PayeeStatus, Paykit,
    PaykitConfig, PaykitError, ReceiptDetails, Refusal, RequestStatus, Resolution, Stage,
    UserConfirmed,
};
use pubky_dispatch_client::app::{
    Collection as DispatchCollection, OpBatch, RecordContent, RecordTarget, SharedRecord,
    DOC_CACHE_MS,
};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::testing::{AppSpec, ScriptedDispatch, TestSigner};
use pubky_dispatch_core::claims::{ClaimStatus, ClaimView, Outcome, MAX_CLAIM_AGE_MS};
use pubky_dispatch_core::message::MessagePlaintext;
use pubky_dispatch_core::ops::{IdInputs, OpKind, RecordPut, RecordVersion};
use pubky_dispatch_core::records::{RemovedApp, DAY_MS};
use pubky_dispatch_core::sealed::SealedValue;

use crate::allowance_executor::{executor_payment_failed, first_grant};
use crate::common::{
    as_listed, draft, endpoint, finish_listing, list_version, reconcile_listed, refuse_writes,
    request_from, store, FinishRestore, World,
};
use crate::credit_once::{paid_request, selling};
use crate::destinations::list_requests_sent;
use crate::divergent::{confirm_refused, edit_held, refused_records};
use crate::not_here::{
    is_paid, moved_doubt, moved_some, on_day_75, one_time, pay, sent_again, signed, Paid,
};
use crate::paid_after_failure::{self, handed_off_with, holds, orphan, renew_all};
use crate::period_payments::{
    by_policy, by_user, details, february, january, march, monthly, period_natural, period_record,
    request_record, requested, subscribed_to, write_payer_record,
};
use crate::periods::period_proof;
use crate::protected_records::inject_proved_delete;
use crate::provider_loss::{declare_loss, executions, follow_loss};
use crate::publishing::pays;
use crate::recovery::idempotent_without_history;
use crate::stored::kept;
use crate::waiting_proofs::{paid, settlement_of};

fn target(collection: Collection, natural: &[u8]) -> RecordTarget {
    RecordTarget::new(
        DispatchCollection::new(collection.name(), collection.fixed_policy()),
        natural,
    )
}

async fn held(app: &Paykit, target: &RecordTarget) -> SharedRecord {
    let key = app.app().record_key(target).unwrap();
    app.app().shared_record(&key).await.unwrap().unwrap()
}

/// The version of the Private Payment List in the record at `target`, as `app` holds it.
async fn version_held(app: &Paykit, target: &RecordTarget) -> ListVersion {
    let held = held(app, target).await;
    let record = PaymentListRecord::read(held.content.value().unwrap(), &app.identity()).unwrap();
    let Body::PrivatePaymentList(list) = record.list.body() else {
        panic!("{record:?}");
    };
    list.version
}

/// Another own app of `signer`'s deletes the record `app` holds at `natural`, and `app` reads
/// the delete.
pub(crate) async fn moved_away(
    signer: &TestSigner,
    app: &mut Paykit,
    collection: Collection,
    natural: &[u8],
) -> RecordTarget {
    moved_away_by("mover", signer, app, collection, natural).await
}

/// [`moved_away`], by the own app named `mover`, which the identity doesn't have yet.
pub(crate) async fn moved_away_by(
    mover: &str,
    signer: &TestSigner,
    app: &mut Paykit,
    collection: Collection,
    natural: &[u8],
) -> RecordTarget {
    let target = target(collection, natural);
    inject_proved_delete(signer, app, &target, natural, mover).await;
    app.receive(None).await.unwrap();
    let copy = held(app, &target).await;
    assert!(copy.deleted && copy.content.value().is_some(), "{copy:?}");
    assert!(!copy.flagged && !copy.not_taken, "{copy:?}");
    assert_eq!(app.app().alarm(), None);
    target
}

/// [`moved_away`], by an own app that the user removes afterwards, distrusted from before the
/// delete. `app` learns that first, so the delete leaves a doubt alone (Dispatch spec 8.2).
async fn moved_by_a_removed_app(
    w: &World,
    signer: &TestSigner,
    app: &mut Paykit,
    collection: Collection,
    natural: &[u8],
) {
    let target = target(collection, natural);
    let removed = RemovedApp {
        app_id: signer.identity().app_keys("mover").app_id_bytes(),
        distrust_from: w.clock.now_ms(),
    };
    w.clock.advance_ms(1_000);
    inject_proved_delete(signer, app, &target, natural, "mover").await;
    signer
        .next_doc(|body| {
            body.apps.retain(|app| app.app_id != removed.app_id);
            body.removed.push(removed);
        })
        .unwrap();
    app.app_mut().refresh_identity().await.unwrap();
    app.receive(None).await.unwrap();
    let copy = held(app, &target).await;
    assert!(copy.may_be_deleted && !copy.deleted, "{copy:?}");
    assert!(copy.content.value().is_some(), "{copy:?}");
    assert!(app.app().flagged_writes().await.unwrap().is_empty());
    assert_eq!(app.app().alarm(), None);
}

/// The method pays what `started` handed off and it left in flight.
async fn finish(w: &World, wallet: &mut Paykit, started: Paid) {
    let Ok(PayOutcome::Pending { attempt_id, .. }) = started else {
        panic!("{started:?}");
    };
    w.rail.settle(&attempt_id, true);
    let paid = wallet.resume_payments().await.unwrap();
    assert!(matches!(paid[..], [PayOutcome::Paid { .. }]), "{paid:?}");
}

fn is_manual_only(paid: &Paid) -> bool {
    let refused = paid.as_ref().err().and_then(PaykitError::refusal);
    matches!(refused, Some(Refusal::ManualOnly))
}

#[tokio::test]
async fn test_over_a_delete_request_is_paid_by_hand_over_the_doubt() {
    let w = World::new();
    let (mut wallet, _shop, request) = sent_again(&w, one_time(&w), 0, false).await;
    wallet.receive(None).await.unwrap();
    assert_eq!(
        as_listed(&wallet, &request).await.status,
        RequestStatus::Open
    );
    let natural = natural_key::request_record(&request.payee, &request.request_hash);
    let target = moved_away(&w.alice, &mut wallet, Collection::PayerActivity, &natural).await;
    // Young, and with no claim that says otherwise: the delete alone tells.
    let shown = as_listed(&wallet, &request).await;
    assert_eq!(shown.status, RequestStatus::MayBePaid);
    assert!(shown.manual_only);
    let over = moved_doubt(&pay(&mut wallet, &request, PayOptions::default()).await);
    assert!(held(&wallet, &target).await.deleted);
    w.rail.next(Behaviour::Hang);
    let started = pay(&mut wallet, &request, over).await;
    // The attempt itself writes the record again, with its mark.
    assert!(!held(&wallet, &target).await.deleted);
    assert!(request_record(&w, &wallet, &request).await.manual_only);
    finish(&w, &mut wallet, started).await;
    let record = request_record(&w, &wallet, &request).await;
    assert!(record.manual_only && record.proof.is_some());
    assert_eq!(
        as_listed(&wallet, &request).await.status,
        RequestStatus::Paid
    );
}

#[tokio::test]
async fn test_over_a_delete_paid_copy_still_says_paid() {
    // The tablet made no payment itself, and the claim is gone: the proof in its copy alone says
    // that the request is paid.
    let w = World::new();
    let mut tablet = w.wallet("tablet").await;
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let start = w.clock.now_ms();
    let draft = paid_after_failure::undated();
    let request = request_from(&mut shop, w.alice_id(), draft).await;
    wallet.receive(None).await.unwrap();
    let paid = pay(&mut wallet, &request, PayOptions::default()).await;
    assert!(is_paid(&paid), "{paid:?}");
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    tablet.receive(None).await.unwrap();
    let natural = natural_key::request_record(&request.payee, &request.request_hash);
    let activity = Collection::PayerActivity;
    let target = moved_away(&w.alice, &mut tablet, activity, &natural).await;
    w.clock.set_ms(start + MAX_CLAIM_AGE_MS / 2);
    let mut wallets = [("wallet", &mut wallet), ("tablet", &mut tablet)];
    renew_all(&w, &mut wallets, &mut shop).await;
    w.clock.set_ms(start + MAX_CLAIM_AGE_MS + DAY_MS);
    finish_listing(&mut tablet).await;
    let claim = tablet.app_mut().read_claim(&obligation).await.unwrap();
    assert!(claim.is_none(), "{claim:?}");
    assert!(held(&tablet, &target).await.deleted);
    let shown = as_listed(&tablet, &request).await;
    assert_eq!(shown.status, RequestStatus::Paid);
    let refused = pay(&mut tablet, &request, PayOptions::default()).await;
    let refused = refused.as_ref().err().and_then(PaykitError::refusal);
    assert_eq!(refused, Some(&Refusal::AlreadyPaid));
    assert_eq!(executions(&w), 1);
}

/// An app finds its own payment made after the record moved. It keeps that to itself: it shows
/// the request paid, sends the proof, makes no new attempt, and writes nothing into the record,
/// whose file may hold more. With `failed`, the method said first that the payment failed. With
/// `restored`, a backup from before all that is restored over the app's store afterwards.
async fn own_payment_found_paid(failed: bool, restored: bool) {
    let w = World::new();
    let storage = store();
    let mut wallet = w.wallet_on("wallet", storage.clone()).await;
    let mut shop = w.shop().await;
    let start = w.clock.now_ms();
    let (request, attempt) =
        handed_off_with(&w, &mut wallet, &mut shop, paid_after_failure::undated()).await;
    if failed {
        w.rail.settle(&attempt, false);
        let told = wallet.resume_payments().await.unwrap();
        assert!(matches!(told[..], [PayOutcome::Failed { .. }]), "{told:?}");
    }
    let backup = wallet.backup().await.unwrap();
    let natural = natural_key::request_record(&request.payee, &request.request_hash);
    let target = moved_away(&w.alice, &mut wallet, Collection::PayerActivity, &natural).await;
    if failed {
        w.rail.complete_after_failure(&attempt);
    } else {
        w.rail.settle(&attempt, true);
    }
    let before = executions(&w);
    let paid = wallet.resume_payments().await.unwrap();
    assert!(matches!(paid[..], [PayOutcome::Paid { .. }]), "{paid:?}");
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    assert_eq!(sales[0].status, PayeeStatus::ProofReceived);
    if restored {
        drop(wallet);
        wallet = crate::blocked::restored_in_place(&w, storage, &backup).await;
        reconcile_listed(&mut wallet).await;
        wallet.finish_restore().await.unwrap();
    }
    if !failed {
        // 400 days later the claim is gone, and only what the app keeps shows the payment.
        let obligation = wallet.payments().await.unwrap()[0].obligation;
        w.clock.set_ms(start + MAX_CLAIM_AGE_MS / 2);
        renew_all(&w, &mut [("wallet", &mut wallet)], &mut shop).await;
        w.clock.set_ms(start + MAX_CLAIM_AGE_MS + DAY_MS);
        finish_listing(&mut wallet).await;
        wallet.resume_payments().await.unwrap();
        assert!(holds(&wallet, &crate::local_state::journal(&attempt)).await);
        let claim = wallet.app_mut().read_claim(&obligation).await.unwrap();
        assert!(claim.is_none(), "{claim:?}");
    }
    if restored {
        // It has no copy of the record either: its entry alone says that the request is paid.
        assert_eq!(held(&wallet, &target).await.content, RecordContent::Deleted);
        let entry = crate::local_state::journal(&attempt);
        let entry = crate::local_state::held_json(&wallet, &entry).await;
        assert!(entry["d"]["record_not_here"].as_bool().unwrap(), "{entry}");
        assert_eq!(executions(&w), before);
        return;
    }
    assert!(held(&wallet, &target).await.deleted);
    let shown = as_listed(&wallet, &request).await;
    assert_eq!(shown.status, RequestStatus::Paid);
    let refused = pay(&mut wallet, &request, PayOptions::default()).await;
    let refused = refused.as_ref().err().and_then(PaykitError::refusal);
    assert_eq!(refused, Some(&Refusal::AlreadyPaid));
    assert_eq!(executions(&w), before);
}

#[tokio::test]
async fn test_over_a_delete_own_payment_found_paid_is_kept_by_its_app() {
    own_payment_found_paid(false, false).await;
}

#[tokio::test]
async fn test_over_a_delete_own_payment_found_paid_after_it_failed_is_kept_by_its_app() {
    own_payment_found_paid(true, false).await;
}

#[tokio::test]
async fn test_over_a_delete_own_payment_found_paid_is_kept_past_an_older_backup_in_place() {
    own_payment_found_paid(false, true).await;
}

/// The method said that a payment under an Allowance failed, and once its record moved that it
/// was made. Its app writes nothing into the record, and the amount stays spent.
#[tokio::test]
async fn test_over_a_delete_failed_allowance_payment_found_paid_stays_spent() {
    let (w, mut wallet, mut shop, allowance) = Box::pin(first_grant()).await;
    let failing = executor_payment_failed(&w, &mut wallet, &mut shop, &allowance);
    let (request, attempt) = Box::pin(failing).await;
    let usage = Box::pin(wallet.reconcile_allowance(&allowance)).await;
    assert_eq!(usage.unwrap().unwrap().lifetime().as_str(), "0");
    let natural = natural_key::request_record(&request.payee, &request.request_hash);
    let activity = Collection::PayerActivity;
    let target = moved_away(&w.alice, &mut wallet, activity, &natural).await;
    w.rail.complete_after_failure(&attempt);
    let paid = Box::pin(wallet.resume_payments()).await.unwrap();
    assert!(matches!(paid[..], [PayOutcome::Paid { .. }]), "{paid:?}");
    assert!(held(&wallet, &target).await.deleted);
    let usage = Box::pin(wallet.reconcile_allowance(&allowance)).await;
    assert_eq!(usage.unwrap().unwrap().lifetime().as_str(), "7");
    // 7 of its 100 are gone.
    let before = executions(&w);
    for (amount, fits) in [("94", false), ("93", true)] {
        let next = draft(amount, w.clock.now_ms());
        let next = Box::pin(request_from(&mut shop, wallet.identity(), next)).await;
        Box::pin(wallet.receive(None)).await.unwrap();
        let paid = Box::pin(wallet.pay_under_allowance(&next, &allowance)).await;
        assert_eq!(is_paid(&paid.outcome), fits, "{amount}: {paid:?}");
    }
    assert_eq!(executions(&w), before + 1);
}

#[tokio::test]
async fn test_over_a_delete_owed_acceptance_is_not_placed() {
    // Stopped before it placed the acceptance of a payment made, the app finds the record moved:
    // its entry finishes, and its copy, which may be older, isn't written back.
    for moved in [true, false] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let request = request_from(&mut shop, w.alice_id(), one_time(&w)).await;
        wallet.receive(None).await.unwrap();
        let paid = pay(&mut wallet, &request, PayOptions::default()).await;
        assert!(is_paid(&paid), "{paid:?}");
        let attempt = paid.unwrap().attempt_id();
        let natural = natural_key::request_record(&request.payee, &request.request_hash);
        let mut record = request_record(&w, &wallet, &request).await;
        let accepted = record.response.take().unwrap();
        let accepted = &accepted.message().msg_id;
        record.msg_ids.retain(|msg_id| msg_id != accepted);
        write_payer_record(&mut wallet, &natural, &record).await;
        let journal = crate::local_state::journal(&attempt);
        let mut entry = crate::local_state::held_json(&wallet, &journal).await;
        entry["d"]["stage"] = serde_json::to_value(Stage::AcceptanceOwed).unwrap();
        crate::local_state::put(&mut wallet, &journal, &entry).await;
        if moved {
            moved_away(&w.alice, &mut wallet, Collection::PayerActivity, &natural).await;
        }
        wallet.resume_payments().await.unwrap();
        let payment = wallet.payments().await.unwrap().remove(0);
        assert_eq!(payment.stage, Stage::Finished);
        let record = held(&wallet, &target(Collection::PayerActivity, &natural)).await;
        assert_eq!(record.deleted, moved);
        let placed = request_record(&w, &wallet, &request).await.response;
        assert_eq!(placed.is_some(), !moved);
    }
}

#[tokio::test]
async fn test_over_a_delete_subscription_is_never_paid_automatically() {
    for moved in [true, false] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let (request, _) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
        let natural = natural_key::request_record(&request.payee, &request.request_hash);
        if moved {
            moved_away(&w.alice, &mut wallet, Collection::PayerActivity, &natural).await;
        }
        let paid = by_policy(&mut wallet, &request, january()).await;
        assert_eq!((is_manual_only(&paid), is_paid(&paid)), (moved, !moved));
    }
}

#[tokio::test]
async fn test_over_a_delete_subscription_puts_each_period_in_doubt() {
    // January is a day old, and its deadline, where it has one, is ahead. Its own record says
    // nothing of the subscription: it may be missing, or be there from the start.
    for (deadline_ahead, period_here) in [(false, false), (true, false), (true, true)] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let mut draft = monthly();
        if deadline_ahead {
            draft = draft.with_period_deadline_s(80 * DAY_MS / 1000);
        }
        let (request, _) = subscribed_to(&w, &mut shop, &mut wallet, draft).await;
        let natural = natural_key::request_record(&request.payee, &request.request_hash);
        // Another own app attempted it: the request record has nothing new to hold.
        let mut record = request_record(&w, &wallet, &request).await;
        record.attempted_periods = vec![january().start_secs()];
        write_payer_record(&mut wallet, &natural, &record).await;
        if period_here {
            let mut period = ActivityRecord::new(ActivitySide::Payer, request.payee);
            period.request_hash = Some(request.request_hash);
            period.billing_period = Some(january());
            let natural = period_natural(&request, january());
            write_payer_record(&mut wallet, &natural, &period).await;
        }
        let shown = as_listed(&wallet, &request).await;
        assert!(shown.periods.iter().all(|period| !period.may_be_paid));
        let activity = Collection::PayerActivity;
        let target = moved_away(&w.alice, &mut wallet, activity, &natural).await;
        w.clock.advance_ms(DAY_MS);
        let shown = as_listed(&wallet, &request).await;
        assert!(shown.periods[0].may_be_paid && !shown.periods[0].paid);
        let paid = by_user(&mut wallet, &request, january(), PayOptions::default()).await;
        let over = moved_doubt(&paid);
        assert_eq!(executions(&w), 0);
        let paid = by_user(&mut wallet, &request, january(), over).await;
        // The payment writes the request's record back, for payment by hand only.
        assert!(!held(&wallet, &target).await.deleted);
        assert!(request_record(&w, &wallet, &request).await.manual_only);
        assert!(is_paid(&paid), "{deadline_ahead} {period_here}: {paid:?}");
        assert_eq!(executions(&w), 1);
    }
}

#[tokio::test]
async fn test_over_a_delete_subscription_written_back_stays_in_doubt() {
    // The payment of February writes the subscription back over a cancellation that may have
    // been moved, so March goes only over the doubt too.
    let w = World::new();
    let (mut wallet, _shop, request, _) = on_day_75(&w, true, false).await;
    let natural = natural_key::request_record(&request.payee, &request.request_hash);
    let activity = Collection::PayerActivity;
    let target = moved_away(&w.alice, &mut wallet, activity, &natural).await;
    for (period, deleted) in [(february(), true), (march(), false)] {
        assert_eq!(held(&wallet, &target).await.deleted, deleted);
        let shown = as_listed(&wallet, &request).await;
        assert_eq!(shown.status, RequestStatus::Subscribed);
        let paid = by_user(&mut wallet, &request, period, PayOptions::default()).await;
        let over = moved_doubt(&paid);
        let paid = by_user(&mut wallet, &request, period, over).await;
        assert!(is_paid(&paid), "{paid:?}");
    }
    assert_eq!(executions(&w), 2);
}

#[tokio::test]
async fn test_over_a_delete_period_is_paid_by_hand_over_the_doubt() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let (request, _) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
    let natural = period_natural(&request, january());
    let mut record = ActivityRecord::new(ActivitySide::Payer, request.payee);
    record.request_hash = Some(request.request_hash);
    record.billing_period = Some(january());
    write_payer_record(&mut wallet, &natural, &record).await;
    let target = moved_away(&w.alice, &mut wallet, Collection::PayerActivity, &natural).await;
    let paid = by_policy(&mut wallet, &request, january()).await;
    assert!(is_manual_only(&paid), "{paid:?}");
    let shown = as_listed(&wallet, &request).await;
    assert!(shown.periods[0].may_be_paid && !shown.periods[0].paid);
    let paid = by_user(&mut wallet, &request, january(), PayOptions::default()).await;
    let over = moved_doubt(&paid);
    w.rail.next(Behaviour::Hang);
    let started = by_user(&mut wallet, &request, january(), over).await;
    assert!(!held(&wallet, &target).await.deleted);
    let record = period_record(&w, &wallet, &request, january()).await;
    assert!(record.unwrap().manual_only);
    finish(&w, &mut wallet, started).await;
    let record = period_record(&w, &wallet, &request, january()).await;
    assert!(record.unwrap().proof.is_some());
}

#[tokio::test]
async fn test_over_a_delete_payees_cancellation_stops_the_payment() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    let request = request_from(&mut shop, w.alice_id(), one_time(&w)).await;
    wallet.receive(None).await.unwrap();
    let natural = natural_key::request_record(&request.payee, &request.request_hash);
    let target = moved_away(&w.alice, &mut wallet, Collection::PayerActivity, &natural).await;
    let sale = shop.payee_activity().await.unwrap()[0].record;
    shop.cancel_sent_request(&sale, None).await.unwrap();
    for _ in 0..2 {
        wallet.receive(None).await.unwrap();
        assert!(held(&wallet, &target).await.deleted);
    }
    let shown = as_listed(&wallet, &request).await;
    assert_eq!(shown.status, RequestStatus::Cancelled);
    let refused = pay(&mut wallet, &request, PayOptions::default()).await;
    let refused = refused.as_ref().err().and_then(PaykitError::refusal);
    assert_eq!(refused, Some(&Refusal::Cancelled));
    assert_eq!(executions(&w), 0);
}

#[tokio::test]
async fn test_over_a_delete_receipt_waits() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    let request = request_from(&mut shop, w.alice_id(), one_time(&w)).await;
    wallet.receive(None).await.unwrap();
    let paid = pay(&mut wallet, &request, PayOptions::default()).await;
    assert!(is_paid(&paid), "{paid:?}");
    let natural = natural_key::request_record(&request.payee, &request.request_hash);
    let target = moved_away(&w.alice, &mut wallet, Collection::PayerActivity, &natural).await;
    shop.receive(None).await.unwrap();
    let sale = shop.payee_activity().await.unwrap()[0].record;
    let receipt = shop.confirm_payment(&sale).await.unwrap();
    assert!(receipt.is_some());
    for _ in 0..2 {
        wallet.receive(None).await.unwrap();
        assert!(held(&wallet, &target).await.deleted);
        assert_eq!(kept(&wallet, "pr/").await.len(), 1);
    }
}

/// How the record of a payment went before its receipt comes, and what the app has of it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Went {
    /// The app keeps its copy over the delete.
    CopyKept,
    /// The app keeps its copy over a delete it can't open yet.
    Unopened,
    /// The app read the delete with no copy of its own.
    NoCopy,
    /// The Dispatch forgot the delete, and the app has nothing but the history record.
    Forgotten,
}

/// What a receipt that doesn't confirm the proof sent leaves as it was, with its record not
/// here: the claim, the app's own entry of the payment, the notices, the record, and the money.
#[derive(Debug, PartialEq)]
struct Unsettled {
    claim: ClaimView,
    entry: serde_json::Value,
    notices: Vec<Notice>,
    record: Option<RecordContent>,
    executions: u64,
}

impl Unsettled {
    /// As `wallet` has it for its payment `attempt`, whose record is at `target`: the method
    /// made it, and its claim still says `failed`.
    async fn of(
        w: &World,
        wallet: &mut Paykit,
        attempt: &AttemptId,
        target: &RecordTarget,
    ) -> Self {
        let obligation = wallet.payments().await.unwrap()[0].obligation;
        let claim = wallet.app_mut().read_claim(&obligation).await.unwrap();
        let claim = claim.unwrap().view;
        assert_eq!(claim.status, ClaimStatus::Free);
        let outcome = claim.attempt(&attempt.to_bytes()).unwrap().outcome;
        assert_eq!(outcome, Outcome::Failed);
        let entry = crate::local_state::journal(attempt);
        let entry = crate::local_state::held_json(wallet, &entry).await;
        assert_eq!(entry["d"]["failed_on_claim"], true);
        let notices = wallet.notices().await.unwrap();
        assert!(notices
            .iter()
            .all(|n| n.kind != NoticeKind::PaidAfterFailed));
        let key = wallet.app().record_key(target).unwrap();
        let record = wallet.app().shared_record(&key).await.unwrap();
        assert!(record
            .as_ref()
            .is_none_or(|held| over(held) || held.content == RecordContent::Deleted));
        Self {
            claim,
            entry,
            notices,
            record: record.map(|held| held.content),
            executions: executions(w),
        }
    }

    /// The receipt of the proof sent came: the claim is settled, and so is the entry, with nothing
    /// written into the record, told or paid.
    async fn settled(
        &self,
        w: &World,
        wallet: &mut Paykit,
        attempt: &AttemptId,
        target: &RecordTarget,
    ) {
        let obligation = wallet.payments().await.unwrap()[0].obligation;
        let claim = wallet.app_mut().read_claim(&obligation).await.unwrap();
        let claim = claim.unwrap().view;
        assert_eq!(claim.status, ClaimStatus::Settled);
        let outcome = claim.attempt(&attempt.to_bytes()).unwrap().outcome;
        assert_eq!(outcome, Outcome::Done);
        let entry = crate::local_state::journal(attempt);
        let entry = crate::local_state::held_json(wallet, &entry).await;
        assert_ne!(entry["d"]["failed_on_claim"], true);
        assert_eq!(wallet.notices().await.unwrap(), self.notices);
        let key = wallet.app().record_key(target).unwrap();
        let record = wallet.app().shared_record(&key).await.unwrap();
        assert_eq!(record.map(|held| held.content), self.record);
        assert_eq!(executions(w), self.executions);
    }
}

/// The hash of the last message `wallet` sent bob: the proof of its payment.
async fn proof_sent(w: &World, wallet: &Paykit) -> [u8; 32] {
    let sent = wallet.app().sent_to(&w.bob_id(), 0, u64::MAX).await;
    sent.unwrap().pop().unwrap().plaintext.hash()
}

/// The method said that a payment failed, and made it after its record had moved. The payee's
/// receipt settles the claim, which still says `failed`, by the app's own entry, and is kept for
/// the record. One that doesn't confirm the proof sent settles nothing (Paykit spec 7.3).
#[tokio::test]
async fn test_over_a_delete_receipt_settles_the_claim_of_a_payment_marked_failed() {
    for went in [
        Went::CopyKept,
        Went::Unopened,
        Went::NoCopy,
        Went::Forgotten,
    ] {
        let w = World::new();
        let scopes = paykit_sdk::AppScopes::new().pay().manage_contacts();
        let mut wallet = w.join(&w.alice, "wallet", scopes.build().unwrap()).await;
        wallet.app_mut().invite(&w.bob_id()).await.unwrap();
        let mut shop = w.shop().await;
        let draft = paid_after_failure::undated();
        let (request, attempt) = handed_off_with(&w, &mut wallet, &mut shop, draft).await;
        w.rail.settle(&attempt, false);
        let told = wallet.resume_payments().await.unwrap();
        assert!(matches!(told[..], [PayOutcome::Failed { .. }]), "{told:?}");
        let backup = wallet.backup().await.unwrap();
        let natural = natural_key::request_record(&request.payee, &request.request_hash);
        let activity = Collection::PayerActivity;
        let target = match went {
            Went::Unopened => deleted_unopened(&w.alice, &mut wallet, activity, &natural).await,
            _ => moved_away(&w.alice, &mut wallet, activity, &natural).await,
        };
        if matches!(went, Went::NoCopy | Went::Forgotten) {
            if went == Went::Forgotten {
                w.clock.advance_ms(MOVED_AFTER_MS);
                moved_some(&mut wallet, Collection::PayerHistory).await;
                let key = wallet.app().record_key(&target).unwrap();
                w.alice.dispatch().drop_record(&key).unwrap();
            }
            drop(wallet);
            wallet = crate::provider_loss::restored(&w, &backup).await;
            reconcile_listed(&mut wallet).await;
            wallet.finish_restore().await.unwrap();
        }
        w.rail.complete_after_failure(&attempt);
        let paid = wallet.resume_payments().await.unwrap();
        assert!(matches!(paid[..], [PayOutcome::Paid { .. }]), "{paid:?}");
        shop.receive(None).await.unwrap();
        wallet.receive(None).await.unwrap();
        let before = Unsettled::of(&w, &mut wallet, &attempt, &target).await;
        // One for another request.
        receipt_naming(&w, &w.bob, &wallet, attempt, vec![[8; 32], [9; 32]]);
        wallet.receive(None).await.unwrap();
        let after = Unsettled::of(&w, &mut wallet, &attempt, &target).await;
        assert_eq!(after, before, "{went:?}");
        let waiting = kept(&wallet, "pr/").await.len();
        // One for another proof than the one sent.
        let refs = vec![[8; 32], request.request_hash];
        receipt_naming(&w, &w.bob, &wallet, attempt, refs);
        wallet.receive(None).await.unwrap();
        let after = Unsettled::of(&w, &mut wallet, &attempt, &target).await;
        assert_eq!(after, before, "{went:?}");
        assert_eq!(kept(&wallet, "pr/").await.len(), waiting + 1, "{went:?}");
        // The shop's own, which names the proof that was sent.
        let sale = shop.payee_activity().await.unwrap()[0].record;
        assert!(shop.confirm_payment(&sale).await.unwrap().is_some());
        // A block holds up no receipt of a payment the wallet made.
        if went == Went::NoCopy {
            wallet.block(&w.bob_id()).await.unwrap();
        }
        for _ in 0..2 {
            wallet.receive(None).await.unwrap();
            before.settled(&w, &mut wallet, &attempt, &target).await;
            let kept = kept(&wallet, "pr/").await.len();
            assert_eq!(kept, waiting + 2, "{went:?}");
        }
    }
}

/// The `shop` of `payee` sends `wallet` a receipt with `refs` that names `attempt`.
pub(crate) fn receipt_naming(
    w: &World,
    payee: &TestSigner,
    wallet: &Paykit,
    attempt: AttemptId,
    refs: Vec<[u8; 32]>,
) {
    receipt_of_period(w, payee, wallet, (attempt, None), refs);
}

/// As [`receipt_naming`], for the Billing Period if one is given.
pub(crate) fn receipt_of_period(
    w: &World,
    payee: &TestSigner,
    wallet: &Paykit,
    (attempt, billing_period): (AttemptId, Option<PeriodRef>),
    refs: Vec<[u8; 32]>,
) {
    let body = PaymentReceipt {
        attempt_id: attempt,
        billing_period,
        metadata: None,
        payment_reference: None,
    };
    let body = body.to_body(refs.len()).unwrap();
    let to = [wallet.app_id()];
    w.inject(
        payee,
        "shop",
        &w.alice,
        &to,
        "paykit.payment_receipt",
        refs,
        body,
    );
}

/// A receipt of a payment without a request names the attempt alone. Without the record, the
/// app's own journal says whose it is: one from someone else, or for another proof than the one
/// sent, settles nothing (Paykit spec 7.3).
#[tokio::test]
async fn test_over_a_delete_receipt_from_someone_else_settles_nothing() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let sells = paykit_sdk::AppScopes::new().request().build().unwrap();
    let _carol = w.join(&w.carol, "shop", sells).await;
    w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 1))
        .await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let on = PayOptions::default().with_endpoint(endpoint("btc-lightning-bolt12"));
    let payment = paykit_sdk::UnrequestedPayment::new(w.bob_id(), crate::common::btc("0.0015"));
    let started = Box::pin(wallet.pay_without_request(payment.with_options(on))).await;
    let attempt = started.outcome.unwrap().attempt_id();
    w.rail.settle(&attempt, false);
    wallet.resume_payments().await.unwrap();
    let backup = wallet.backup().await.unwrap();
    let natural = natural_key::payer_payment_record(&w.alice_id(), &attempt);
    let target = moved_away(&w.alice, &mut wallet, Collection::PayerActivity, &natural).await;
    drop(wallet);
    let mut wallet = crate::provider_loss::restored(&w, &backup).await;
    reconcile_listed(&mut wallet).await;
    wallet.finish_restore().await.unwrap();
    w.rail.complete_after_failure(&attempt);
    let paid = wallet.resume_payments().await.unwrap();
    assert!(matches!(paid[..], [PayOutcome::Paid { .. }]), "{paid:?}");
    wallet.receive(None).await.unwrap();
    let before = Unsettled::of(&w, &mut wallet, &attempt, &target).await;
    let sent = proof_sent(&w, &wallet).await;
    for (at, (payee, proof)) in [(&w.carol, sent), (&w.bob, [8; 32])]
        .into_iter()
        .enumerate()
    {
        receipt_naming(&w, payee, &wallet, attempt, vec![proof]);
        wallet.receive(None).await.unwrap();
        let after = Unsettled::of(&w, &mut wallet, &attempt, &target).await;
        assert_eq!(after, before);
        assert_eq!(kept(&wallet, "pr/").await.len(), at + 1);
    }
    receipt_naming(&w, &w.bob, &wallet, attempt, vec![sent]);
    wallet.receive(None).await.unwrap();
    before.settled(&w, &mut wallet, &attempt, &target).await;
    assert_eq!(kept(&wallet, "pr/").await.len(), 3);
}

/// A receipt for a payment that the app has no record of is kept once records were moved, and
/// has nowhere to go before. From someone the user blocked it creates nothing.
#[tokio::test]
async fn test_over_a_delete_receipt_with_no_record_is_kept_once_records_were_moved() {
    for (moved, blocked, waiting) in [(true, false, 1), (false, false, 0), (true, true, 0)] {
        let w = World::new();
        let scopes = paykit_sdk::AppScopes::new().pay().manage_contacts();
        let mut wallet = w.join(&w.alice, "wallet", scopes.build().unwrap()).await;
        let mut shop = w.shop().await;
        shop.app_mut().invite(&w.alice_id()).await.unwrap();
        if moved {
            moved_some(&mut wallet, Collection::PayerHistory).await;
        }
        let (_, request) = signed(&w, one_time(&w));
        let attempt = AttemptId::from_bytes([9; 16]);
        let refs = vec![[8; 32], request.request_hash];
        receipt_naming(&w, &w.bob, &wallet, attempt, refs);
        if blocked {
            wallet.block(&w.bob_id()).await.unwrap();
        }
        for _ in 0..2 {
            wallet.receive(None).await.unwrap();
            assert_eq!(
                kept(&wallet, "pr/").await.len(),
                waiting,
                "{moved} {blocked}"
            );
        }
    }
}

/// Whether `held` is a copy over a delete, one the app can't open yet too.
fn over(held: &SharedRecord) -> bool {
    held.deleted || held.may_be_deleted
}

/// `shop` credits the proof of `record` only once its user has seen that the payment may be
/// credited already, under the record that was moved, and then once.
pub(crate) async fn credited_by_hand(shop: &mut Paykit, record: &[u8; 32]) {
    let refused = [
        shop.verify_payment(record).await.unwrap_err(),
        shop.confirm_payment(record).await.unwrap_err(),
    ];
    for error in &refused {
        assert_eq!(error.refusal(), Some(&Refusal::MaybeCredited), "{error:?}");
    }
    let held = shop.app().shared_record(record).await.unwrap();
    assert!(held.is_none_or(|held| over(&held) || held.content == RecordContent::Deleted));
    let seen = ReceiptDetails::new().with_maybe_credited_confirmed(UserConfirmed::new());
    let receipt = shop.confirm_payment_with(record, seen).await.unwrap();
    assert!(receipt.is_some());
    let held = shop.app().shared_record(record).await.unwrap().unwrap();
    assert!(!over(&held) && !held.not_taken, "{held:?}");
    assert!(held.content.value().is_some(), "{held:?}");
    assert_eq!(shop.confirm_payment(record).await.unwrap(), receipt);
}

#[tokio::test]
async fn test_over_a_delete_payees_late_proof_is_credited_only_by_hand() {
    // A request, or a Billing Period, whose request is here or was deleted too; and over a
    // delete the app can't open.
    for (recurring, request_deleted, unopened) in [
        (false, false, false),
        (true, false, false),
        (true, true, false),
        (false, false, true),
        (true, false, true),
        (true, true, true),
    ] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let (request, natural) = if recurring {
            let (request, sale) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
            let first = details(january(), "lnbc1january", january().ends_at);
            shop.send_period_details(&sale, first).await.unwrap();
            let natural = period_natural(&request, january());
            (request, natural)
        } else {
            shop.app_mut().invite(&w.alice_id()).await.unwrap();
            let request = request_from(&mut shop, w.alice_id(), one_time(&w)).await;
            let natural = natural_key::request_record(&request.payee, &request.request_hash);
            (request, natural)
        };
        wallet.receive(None).await.unwrap();
        let of_request = natural_key::request_record(&request.payee, &request.request_hash);
        let request_record = target(Collection::PayeeActivity, &of_request);
        let side = Collection::PayeeActivity;
        let target = if unopened {
            deleted_unopened(&w.bob, &mut shop, side, &natural).await
        } else {
            moved_away(&w.bob, &mut shop, side, &natural).await
        };
        // The copy may lack a proof written since, so it isn't shown as unpaid.
        assert_eq!(shop.payee_activity().await.unwrap().left_out, 1);
        if request_deleted && unopened {
            deleted_unopened_by("laptop", &w.bob, &mut shop, side, &of_request).await;
        } else if request_deleted {
            moved_away_by("laptop", &w.bob, &mut shop, side, &of_request).await;
        }
        let options = PayOptions::default();
        let paid = if recurring {
            by_user(&mut wallet, &request, january(), options).await
        } else {
            pay(&mut wallet, &request, options).await
        };
        assert!(is_paid(&paid), "{paid:?}");
        for _ in 0..2 {
            shop.receive(None).await.unwrap();
            assert!(over(&held(&shop, &target).await), "{recurring}");
            // A one-time request's payment sends its acceptance too.
            let waiting = if recurring { 1 } else { 2 };
            assert_eq!(kept(&shop, "pr/").await.len(), waiting, "{recurring}");
        }
        // Its user is shown the proof, not an unpaid request.
        let shown = shop.payee_activity().await.unwrap();
        assert_eq!((shown.entries.len(), shown.left_out), (1, 0));
        let record = if recurring {
            assert!(shown[0].periods[0].paid && !shown[0].periods[0].credited);
            shown[0].periods[0].record
        } else {
            assert_eq!(shown[0].status, PayeeStatus::ProofReceived);
            shown[0].record
        };
        credited_by_hand(&mut shop, &record).await;
        shop.receive(None).await.unwrap();
        assert!(kept(&shop, "pr/").await.is_empty(), "{recurring}");
        let written = held(&shop, &request_record).await;
        assert!(!over(&written) && !written.not_taken, "{written:?}");
        let shown = shop.payee_activity().await.unwrap();
        assert!(!recurring || shown[0].periods[0].credited);
        assert!(recurring || shown[0].status == PayeeStatus::Receipted);
    }
}

#[tokio::test]
async fn test_over_a_delete_proof_of_a_period_an_app_never_held_is_credited_only_by_hand() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let (request, sale) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
    let first = details(january(), "lnbc1january", january().ends_at);
    shop.send_period_details(&sale, first).await.unwrap();
    let natural = period_natural(&request, january());
    moved_away(&w.bob, &mut shop, Collection::PayeeActivity, &natural).await;
    let mut till = w.join(&w.bob, "till", selling()).await;
    finish_listing(&mut till).await;
    let body = period_proof(&w, shop.app_id(), january()).await;
    let (to, refs) = ([till.app_id()], vec![request.request_hash]);
    w.inject(
        &w.alice,
        "wallet",
        &w.bob,
        &to,
        "paykit.payment_proof",
        refs,
        body,
    );
    // The first write names no version and meets the delete.
    for _ in 0..3 {
        till.receive(None).await.unwrap();
    }
    let shown = till.payee_activity().await.unwrap();
    assert_eq!(shown[0].periods.len(), 1);
    credited_by_hand(&mut till, &shown[0].periods[0].record).await;
}

/// `next`, the service alice uses since her provider loss, takes `proof` from the wallet of bob
/// for her `app`.
fn proof_comes(w: &World, next: &ScriptedDispatch, app: &Paykit, proof: &MessagePlaintext) {
    let keys = w.bob.identity().app_keys("wallet");
    let cert = w.bob.dispatch().app(&keys.app_id_bytes()).cert.unwrap();
    next.send_plaintext(w.bob_id(), &cert, proof, &[app.app_id()])
        .unwrap();
}

#[tokio::test]
async fn test_over_a_delete_after_loss_proof_of_a_period_never_held_is_credited_by_hand() {
    // The shop is alice's here, and hers is the loss. The credit reads the record's place again
    // before it writes there, so it waits for a divergence only that read shows.
    for divergent in [false, true] {
        let w = World::new();
        let mut shop = w.join(&w.alice, "shop", selling()).await;
        let pays = AppScopes::new().pay().build().unwrap();
        let mut wallet = w.join(&w.bob, "wallet", pays).await;
        wallet.app_mut().invite(&w.alice_id()).await.unwrap();
        shop.app_mut().invite(&w.bob_id()).await.unwrap();
        let request = request_from(&mut shop, w.bob_id(), monthly()).await;
        wallet.receive(None).await.unwrap();
        wallet.accept_subscription(&request).await.unwrap();
        shop.receive(None).await.unwrap();
        let sale = shop.payee_activity().await.unwrap()[0].record;
        let first = details(january(), "lnbc1january", january().ends_at);
        shop.send_period_details(&sale, first).await.unwrap();
        let natural = period_natural(&request, january());
        let side = Collection::PayeeActivity;
        let target = moved_away(&w.alice, &mut shop, side, &natural).await;
        let mut till = w.join(&w.alice, "till", selling()).await;
        finish_listing(&mut till).await;
        till.app_mut().read_record(&target).await.unwrap();
        assert_eq!(held(&till, &target).await.content, RecordContent::Deleted);
        let next = declare_loss(&w);
        follow_loss(&mut till).await;
        assert_eq!(held(&till, &target).await.content, RecordContent::Deleted);
        till.app_mut().invite(&w.bob_id()).await.unwrap();
        let body = period_proof(&w, shop.app_id(), january()).await;
        let (kind, refs) = ("paykit.payment_proof", vec![request.request_hash]);
        let proof = w.sign_as(&w.bob, "wallet", &w.alice, kind, refs, body);
        proof_comes(&w, &next, &till, &proof);
        till.receive(None).await.unwrap();
        assert_eq!(kept(&till, "pr/").await.len(), 1);
        let shown = till.payee_activity().await.unwrap();
        let record = shown[0].periods[0].record;
        if divergent {
            next.make_divergent([0x5a; 16], record, [7; 32]).unwrap();
            let seen = ReceiptDetails::new().with_maybe_credited_confirmed(UserConfirmed::new());
            let refused = till.confirm_payment_with(&record, seen).await.unwrap_err();
            assert_eq!(refused_records(&refused), vec![(record, true, true)]);
            confirm_refused(&mut till, &refused).await;
        }
        credited_by_hand(&mut till, &record).await;
        assert!(kept(&till, "pr/").await.is_empty());
    }
}

#[tokio::test]
async fn test_over_a_delete_holds_no_other_credit_of_an_app_that_never_held_the_record() {
    // Another own app credited a payment and moved its record. An app that joins later credits
    // other payments, with a request and without one, and asks its user nothing. The moved
    // payment it never credits again: its settlement's mark says so. The same goes while nothing
    // proves which version the delete has.
    for proved in [true, false] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let attempt = paid(&w, &mut wallet, &mut shop).await;
        shop.receive(None).await.unwrap();
        let sale = shop.payee_activity().await.unwrap()[0].record;
        assert!(shop.confirm_payment(&sale).await.unwrap().is_some());
        let copy = shop.app().shared_record(&sale).await.unwrap().unwrap();
        let copy = copy.content.value().unwrap();
        let record = ActivityRecord::read(copy, &w.bob_id(), ActivitySide::Payee).unwrap();
        let moved = record.proof.unwrap().message().body.clone();
        let on = endpoint("btc-lightning-bolt12");
        let natural = natural_key::payee_payment_record(&on, &settlement_of(&w, attempt).await);
        let side = Collection::PayeeActivity;
        let target = moved_away(&w.bob, &mut shop, side, &natural).await;
        let (disk, config) = (store(), PaykitConfig::default());
        let mut till = w
            .join_with(&w.bob, "till", selling(), config, Arc::clone(&disk))
            .await;
        finish_listing(&mut till).await;
        till.app_mut().read_record(&target).await.unwrap();
        if !proved {
            edit_held(&disk, &till.app_id(), &sale, |row| {
                row["authenticated"] = false.into();
            });
            let care = till.app().records_needing_care(side.name()).await.unwrap();
            assert_eq!(care.len(), 1);
        }
        let deleted = held(&till, &target).await;
        assert_eq!(deleted.content, RecordContent::Deleted);
        assert_eq!(deleted.authenticated, proved);

        w.clock.advance_ms(DOC_CACHE_MS);
        paid(&w, &mut wallet, &mut till).await;
        till.receive(None).await.unwrap();
        let shown = till.payee_activity().await.unwrap();
        assert_eq!(shown.entries.len(), 1, "{proved}");
        let credit = till.confirm_payment(&shown[0].record).await;
        assert!(matches!(credit, Ok(Some(_))), "{proved}: {credit:?}");
        let bolt11 = "btc-lightning-bolt11";
        let (_, requested) = paid_request(&w, &mut till, &mut wallet, bolt11, [0x52; 32]).await;
        let credit = till.confirm_payment(&requested).await;
        assert!(matches!(credit, Ok(Some(_))), "{proved}: {credit:?}");
        let asked = till.notices().await.unwrap();
        let asks = |notice: &Notice| notice.kind == NoticeKind::CreditNeedsUser;
        assert!(!asked.iter().any(asks), "{proved}: {asked:?}");

        let (to, kind) = ([till.app_id()], "paykit.payment_proof");
        w.inject(&w.alice, "wallet", &w.bob, &to, kind, vec![], moved);
        for _ in 0..2 {
            till.receive(None).await.unwrap();
        }
        assert!(kept(&till, "pr/").await.is_empty(), "{proved}");
        assert!(till.confirm_payment(&sale).await.is_err(), "{proved}");
        assert_eq!(till.payee_activity().await.unwrap().entries.len(), 2);
    }
}

#[tokio::test]
async fn test_over_a_delete_proof_in_the_payees_copy_is_credited_only_by_hand() {
    // Another own app may have credited it before the record was deleted.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    let request = request_from(&mut shop, w.alice_id(), one_time(&w)).await;
    wallet.receive(None).await.unwrap();
    let paid = pay(&mut wallet, &request, PayOptions::default()).await;
    assert!(is_paid(&paid), "{paid:?}");
    shop.receive(None).await.unwrap();
    let natural = natural_key::request_record(&request.payee, &request.request_hash);
    moved_away(&w.bob, &mut shop, Collection::PayeeActivity, &natural).await;
    let shown = shop.payee_activity().await.unwrap();
    assert_eq!((shown.entries.len(), shown.left_out), (1, 0));
    assert_eq!(shown[0].status, PayeeStatus::ProofReceived);
    credited_by_hand(&mut shop, &shown[0].record).await;
}

/// Whoever deleted the record may have moved it paid, or credited: also an app that the user
/// distrusts since.
#[tokio::test]
async fn test_over_a_delete_by_a_removed_app_is_paid_and_credited_by_hand() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    let request = request_from(&mut shop, w.alice_id(), one_time(&w)).await;
    wallet.receive(None).await.unwrap();
    let natural = natural_key::request_record(&request.payee, &request.request_hash);
    let of_payer = Collection::PayerActivity;
    moved_by_a_removed_app(&w, &w.alice, &mut wallet, of_payer, &natural).await;
    let shown = as_listed(&wallet, &request).await;
    assert_eq!(shown.status, RequestStatus::MayBePaid);
    assert!(shown.manual_only);
    let over = moved_doubt(&pay(&mut wallet, &request, PayOptions::default()).await);
    let paid = pay(&mut wallet, &request, over).await;
    assert!(is_paid(&paid), "{paid:?}");
    shop.receive(None).await.unwrap();
    let of_payee = Collection::PayeeActivity;
    moved_by_a_removed_app(&w, &w.bob, &mut shop, of_payee, &natural).await;
    let shown = shop.payee_activity().await.unwrap();
    assert_eq!((shown.entries.len(), shown.left_out), (1, 0));
    assert_eq!(shown[0].status, PayeeStatus::ProofReceived);
    credited_by_hand(&mut shop, &shown[0].record).await;
}

#[tokio::test]
async fn test_over_a_delete_payee_writes_no_further_proof_of_a_payment() {
    // One settlement, proved again under a new message. Nothing is kept of the proof once the
    // app has seen the settlement's mark.
    for credited in [true, false] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let attempt = paid(&w, &mut wallet, &mut shop).await;
        shop.receive(None).await.unwrap();
        let sale = shop.payee_activity().await.unwrap()[0].record;
        if credited {
            assert!(shop.confirm_payment(&sale).await.unwrap().is_some());
        }
        let copy = shop.app().shared_record(&sale).await.unwrap().unwrap();
        let copy = copy.content.value().unwrap();
        let record = ActivityRecord::read(copy, &w.bob_id(), ActivitySide::Payee).unwrap();
        let body = record.proof.unwrap().message().body.clone();
        let on = endpoint("btc-lightning-bolt12");
        let natural = natural_key::payee_payment_record(&on, &settlement_of(&w, attempt).await);
        let target = moved_away(&w.bob, &mut shop, Collection::PayeeActivity, &natural).await;
        let to = [shop.app_id()];
        w.inject(
            &w.alice,
            "wallet",
            &w.bob,
            &to,
            "paykit.payment_proof",
            vec![],
            body,
        );
        for _ in 0..2 {
            shop.receive(None).await.unwrap();
            assert!(held(&shop, &target).await.deleted, "{credited}");
            let waiting = kept(&shop, "pr/").await.len();
            assert_eq!(waiting, usize::from(!credited));
        }
        if !credited {
            // Its settlement has no mark, which alone decides: it is credited as ever.
            assert!(shop.confirm_payment(&sale).await.unwrap().is_some());
        }
    }
}

#[tokio::test]
async fn test_over_a_delete_payee_still_shows_a_credited_sale() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    let request = request_from(&mut shop, w.alice_id(), one_time(&w)).await;
    wallet.receive(None).await.unwrap();
    let paid = pay(&mut wallet, &request, PayOptions::default()).await;
    assert!(is_paid(&paid), "{paid:?}");
    shop.receive(None).await.unwrap();
    let sale = shop.payee_activity().await.unwrap()[0].record;
    shop.confirm_payment(&sale).await.unwrap();
    let natural = natural_key::request_record(&request.payee, &request.request_hash);
    moved_away(&w.bob, &mut shop, Collection::PayeeActivity, &natural).await;
    let shown = shop.payee_activity().await.unwrap();
    assert_eq!((shown.entries.len(), shown.left_out), (1, 0));
    assert_eq!(shown[0].status, PayeeStatus::Receipted);
}

#[tokio::test]
async fn test_over_a_delete_period_details_wait() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let (request, sale) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
    let natural = period_natural(&request, january());
    let mut record = ActivityRecord::new(ActivitySide::Payer, request.payee);
    record.request_hash = Some(request.request_hash);
    record.billing_period = Some(january());
    write_payer_record(&mut wallet, &natural, &record).await;
    let target = moved_away(&w.alice, &mut wallet, Collection::PayerActivity, &natural).await;
    let first = details(january(), "lnbc1january", january().ends_at);
    shop.send_period_details(&sale, first).await.unwrap();
    for _ in 0..2 {
        wallet.receive(None).await.unwrap();
        assert!(held(&wallet, &target).await.deleted);
        assert_eq!(kept(&wallet, "pr/").await.len(), 1);
    }
}

#[tokio::test]
async fn test_over_a_delete_payee_sends_no_details() {
    for opens in [Opens::Now, Opens::NotYet] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let (request, sale) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
        let until = january().ends_at;
        let first = details(january(), "lnbc1january", until);
        shop.send_period_details(&sale, first).await.unwrap();
        let natural = period_natural(&request, january());
        let sales = Collection::PayeeActivity;
        match opens {
            Opens::Now => moved_away(&w.bob, &mut shop, sales, &natural).await,
            Opens::NotYet => deleted_unopened(&w.bob, &mut shop, sales, &natural).await,
        };
        let again = details(january(), "lnbc1again", until);
        let refused = shop.send_period_details(&sale, again).await.unwrap_err();
        // Told apart from a record that doesn't read.
        let moved = Refusal::HeldForUser(HeldForUserReason::RecordUnreadable(
            "Paykit spec 6.1: the period's record may have been moved",
        ));
        assert_eq!(refused.refusal(), Some(&moved), "{opens:?}");
    }
}

/// Over a delete, also one the app can't open yet, nothing is done under an Allowance: a
/// subscription whose request's record is gone isn't accepted, and a period whose own is gone
/// isn't paid.
#[tokio::test]
async fn test_over_a_delete_subscription_does_nothing_under_an_allowance() {
    for (opens, of_the_request) in [
        (Opens::Now, true),
        (Opens::NotYet, true),
        (Opens::Now, false),
        (Opens::NotYet, false),
    ] {
        let (w, mut wallet, mut shop, allowance) = Box::pin(first_grant()).await;
        let request = Box::pin(requested(&w, &mut shop, &mut wallet, monthly())).await;
        let mut record = ActivityRecord::new(ActivitySide::Payer, request.payee);
        record.request_hash = Some(request.request_hash);
        record.billing_period = Some(january());
        let mut natural = period_natural(&request, january());
        write_payer_record(&mut wallet, &natural, &record).await;
        if of_the_request {
            natural = natural_key::request_record(&request.payee, &request.request_hash);
        }
        let activity = Collection::PayerActivity;
        match opens {
            Opens::Now => moved_away(&w.alice, &mut wallet, activity, &natural).await,
            Opens::NotYet => deleted_unopened(&w.alice, &mut wallet, activity, &natural).await,
        };
        let accepted =
            Box::pin(wallet.accept_subscription_under_allowance(&request, &allowance)).await;
        if of_the_request {
            let refused = accepted.unwrap_err();
            assert_eq!(refused.refusal(), Some(&Refusal::ManualOnly), "{opens:?}");
            continue;
        }
        accepted.unwrap();
        let paid = Box::pin(wallet.pay_period_under_allowance(&request, &january())).await;
        assert!(is_manual_only(&paid.outcome), "{opens:?}: {paid:?}");
        assert_eq!(executions(&w), 0);
    }
}

#[tokio::test]
async fn test_over_a_delete_list_is_not_used() {
    for deleted in [None, Some(Opens::Now), Some(Opens::NotYet)] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 1))
            .await;
        wallet.receive(None).await.unwrap();
        if let Some(opens) = deleted {
            list_deleted(&w, &mut wallet, &shop, opens).await;
        }
        let is_used = deleted.is_none();
        assert_eq!(pays(&w, &mut wallet).await, is_used, "{deleted:?}");
        // The payer asks for a newer one instead.
        let asked = list_requests_sent(&w, &wallet).await.len();
        assert_eq!(asked, usize::from(!is_used), "{deleted:?}");
    }
}

#[tokio::test]
async fn test_over_a_delete_newer_list_is_used() {
    // It is written over the delete, also once the service has forgotten that, and while the app
    // can't open it.
    for (opens, forgotten) in [
        (Opens::Now, false),
        (Opens::Now, true),
        (Opens::NotYet, false),
    ] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let to = [wallet.app_id()];
        w.list_to_alice(&mut shop, &to, list_version(1, 1)).await;
        wallet.receive(None).await.unwrap();
        let target = list_deleted(&w, &mut wallet, &shop, opens).await;
        if forgotten {
            let key = wallet.app().record_key(&target).unwrap();
            w.alice.dispatch().drop_record(&key).unwrap();
            reconcile_listed(&mut wallet).await;
        }
        assert!(!pays(&w, &mut wallet).await, "{opens:?} {forgotten}");
        w.list_to_alice(&mut shop, &to, list_version(1, 2)).await;
        wallet.receive(None).await.unwrap();
        let list = held(&wallet, &target).await;
        assert!(!list.deleted && !list.may_be_deleted, "{list:?}");
        assert_eq!(version_held(&wallet, &target).await, list_version(1, 2));
        assert!(pays(&w, &mut wallet).await, "{opens:?} {forgotten}");
    }
}

#[tokio::test]
async fn test_over_a_delete_old_list_is_held_for_a_newer_one() {
    // A list 30 days old is newer than the app's copy, and may still be older than the one in the
    // moved record. It comes after the delete, or was held, its write refused, before that. A
    // younger one is used. The user may take the old one by hand.
    for (held_before, old) in [(false, true), (false, false), (true, true), (true, false)] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let to = [wallet.app_id()];
        w.list_to_alice(&mut shop, &to, list_version(1, 1)).await;
        wallet.receive(None).await.unwrap();
        if !held_before {
            list_deleted(&w, &mut wallet, &shop, Opens::Now).await;
        }
        w.list_to_alice(&mut shop, &to, list_version(1, 2)).await;
        if held_before {
            refuse_writes(&w.alice, 2);
            wallet.receive(None).await.unwrap();
            assert_eq!(wallet.held_lists().await.unwrap().len(), 1);
            // The delete comes with the time that makes the list old, before it is tried again.
            let natural = natural_key::payment_list(&shop.identity(), &shop.app_id());
            let list = target(Collection::PaymentLists, &natural);
            inject_proved_delete(&w.alice, &wallet, &list, &natural, "mover").await;
        }
        w.clock.advance_ms(MOVED_AFTER_MS - u64::from(!old));
        for _ in 0..3 {
            wallet.receive(None).await.unwrap();
        }
        let natural = natural_key::payment_list(&shop.identity(), &shop.app_id());
        let target = target(Collection::PaymentLists, &natural);
        let waiting = wallet.held_lists().await.unwrap();
        assert_eq!(waiting.len(), usize::from(old), "{held_before} {old}");
        assert_eq!(held(&wallet, &target).await.deleted, old, "{held_before}");
        if let Some(list) = waiting.first() {
            let confirmed = UserConfirmed::new();
            wallet.confirm_held_list(list, confirmed).await.unwrap();
            assert!(!held(&wallet, &target).await.deleted, "{held_before}");
            assert!(wallet.held_lists().await.unwrap().is_empty());
        }
        assert_eq!(version_held(&wallet, &target).await, list_version(1, 2));
    }
}

#[tokio::test]
async fn test_over_a_delete_request_an_app_never_held_opens_for_payment_by_hand() {
    let w = World::new();
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    let (plaintext, request) = signed(&w, one_time(&w));
    w.deliver(&w.bob, "shop", &w.alice, &[phone.app_id()], &plaintext);
    phone.receive(None).await.unwrap();
    let natural = natural_key::request_record(&request.payee, &request.request_hash);
    moved_away(&w.alice, &mut phone, Collection::PayerActivity, &natural).await;
    let mut tablet = w.wallet("tablet").await;
    finish_listing(&mut tablet).await;
    w.deliver(&w.bob, "shop", &w.alice, &[tablet.app_id()], &plaintext);
    // The first write names no version and meets the delete.
    for _ in 0..3 {
        tablet.receive(None).await.unwrap();
    }
    let opened = tablet.request(&request).await;
    assert!(
        opened.is_ok(),
        "the request is not opened again: {opened:?}"
    );
    let shown = as_listed(&tablet, &request).await;
    assert!(shown.manual_only);
    assert!(request_record(&w, &tablet, &request).await.manual_only);
    let paid = pay(&mut tablet, &request, PayOptions::default()).await;
    assert!(is_paid(&paid), "{paid:?}");
}

/// When the app gets the key that opens a delete.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Opens {
    Now,
    NotYet,
}

/// Another own app of alice's deletes the record of the list `wallet` holds from `shop`.
async fn list_deleted(w: &World, wallet: &mut Paykit, shop: &Paykit, opens: Opens) -> RecordTarget {
    let natural = natural_key::payment_list(&shop.identity(), &shop.app_id());
    let lists = Collection::PaymentLists;
    match opens {
        Opens::Now => moved_away(&w.alice, wallet, lists, &natural).await,
        Opens::NotYet => deleted_unopened(&w.alice, wallet, lists, &natural).await,
    }
}

/// Another own app of `signer`'s deletes the record `app` holds at `natural`, sealed at a data
/// epoch whose key `app` doesn't get: it can't open what has the size of a delete.
async fn deleted_unopened(
    signer: &TestSigner,
    app: &mut Paykit,
    collection: Collection,
    natural: &[u8],
) -> RecordTarget {
    deleted_unopened_by("mover", signer, app, collection, natural).await
}

/// [`deleted_unopened`], by the own app named `mover`, which the identity doesn't have yet.
async fn deleted_unopened_by(
    mover: &str,
    signer: &TestSigner,
    app: &mut Paykit,
    collection: Collection,
    natural: &[u8],
) -> RecordTarget {
    let target = target(collection, natural);
    let before = held(app, &target).await;
    signer.next_doc(|body| body.data_epoch += 1).unwrap();
    let epoch = signer.dispatch().identity_doc().unwrap().data_epoch();
    let read_scope = target.collection.policy.read_scope.as_str();
    let collection = app.app().collection_id(&target.collection.name);
    let blinded_key = app.app().naming_key().record_blind(&collection, natural);
    let key = signer.identity().key().scope_key(epoch, read_scope);
    let own = app.identity();
    let sealed = SealedValue::seal(&key, &own, epoch, read_scope, &before.key, &[]);
    let mover = signer.identity().app_keys(mover);
    signer
        .register_app(&mover, &AppSpec::new(&[read_scope]))
        .unwrap();
    let delete = OpKind::RecordPut(RecordPut {
        key: before.key,
        collection,
        policy: target.collection.policy.clone(),
        expected_version: before.version,
        value_sealed: sealed.unwrap(),
        id_inputs: IdInputs { blinded_key },
    });
    signer.dispatch().app_op(&mover, delete).unwrap();
    // The app gets the keys of the next epoch alone: it can write, but not open the delete.
    signer.next_doc(|body| body.data_epoch += 1).unwrap();
    keys_from(signer, app, epoch + 1);
    app.receive(None).await.unwrap();
    let copy = held(app, &target).await;
    assert!(copy.may_be_deleted && !copy.deleted && copy.content.value().is_some());
    target
}

/// Another own app of bob's writes his `shop`'s record at `natural` and deletes it, and the shop
/// reads only the delete.
pub(crate) async fn written_and_deleted(w: &World, shop: &mut Paykit, natural: &[u8]) {
    let target = target(Collection::PayeeActivity, natural);
    write_then_delete(&w.bob, shop, &target, natural);
    shop.receive(None).await.unwrap();
    assert_eq!(held(shop, &target).await.content, RecordContent::Deleted);
}

/// Another own app of `signer` writes the record `target` at `natural`, and deletes it. `app`,
/// which names the record, reads neither.
pub(crate) fn write_then_delete(
    signer: &TestSigner,
    app: &Paykit,
    target: &RecordTarget,
    natural: &[u8],
) {
    let key = app.app().record_key(target).unwrap();
    let read_scope = target.collection.policy.read_scope.as_str();
    let mover = signer.identity().app_keys("mover");
    signer
        .register_app(&mover, &AppSpec::new(&[read_scope]))
        .unwrap();
    let collection = app.app().collection_id(&target.collection.name);
    let epoch = app.app().data_epoch();
    let scope_key = app.app().scope_key(epoch, read_scope).unwrap();
    let blinded_key = app.app().naming_key().record_blind(&collection, natural);
    for value in [b"{}".as_slice(), &[]] {
        let own = app.identity();
        let sealed = SealedValue::seal(&scope_key, &own, epoch, read_scope, &key, value);
        let current = signer.dispatch().record(&key);
        let put = OpKind::RecordPut(RecordPut {
            key,
            collection,
            policy: target.collection.policy.clone(),
            expected_version: current.map_or(RecordVersion::NONE, |held| held.state.version),
            value_sealed: sealed.unwrap(),
            id_inputs: IdInputs { blinded_key },
        });
        signer.dispatch().app_op(&mover, put).unwrap();
    }
}

/// `signer` gives `app` the keys of its data epochs from `first` on.
pub(crate) fn keys_from(signer: &TestSigner, app: &Paykit, first: u64) {
    let cert = app.app().cert().clone();
    crate::unrequested::store_bundle_at(signer, signer.dispatch(), app.app_id(), &cert, first);
}

/// A delete the app can't open yet leaves its copy in the doubt of any delete, whatever its date,
/// and a payment by hand over that writes the record back.
#[tokio::test]
async fn test_over_a_delete_unopened_request_is_paid_by_hand_over_the_doubt() {
    for (after_ms, key_comes) in [(0, false), (0, true), (MOVED_AFTER_MS, false)] {
        let w = World::new();
        let (mut wallet, _shop, request) = sent_again(&w, one_time(&w), 0, false).await;
        wallet.receive(None).await.unwrap();
        w.clock.advance_ms(after_ms);
        let natural = natural_key::request_record(&request.payee, &request.request_hash);
        let activity = Collection::PayerActivity;
        let target = deleted_unopened(&w.alice, &mut wallet, activity, &natural).await;
        if key_comes {
            keys_from(&w.alice, &wallet, 1);
            wallet.receive(None).await.unwrap();
            assert!(held(&wallet, &target).await.deleted);
        }
        let shown = as_listed(&wallet, &request).await;
        assert_eq!(shown.status, RequestStatus::MayBePaid);
        assert!(shown.manual_only);
        let paid = pay(&mut wallet, &request, PayOptions::default()).await;
        let over = moved_doubt(&paid);
        assert_eq!(executions(&w), 0);
        let paid = pay(&mut wallet, &request, over).await;
        assert!(is_paid(&paid), "{after_ms} {key_comes}: {paid:?}");
        assert_eq!(executions(&w), 1);
        let written = held(&wallet, &target).await;
        assert!(!written.deleted && !written.not_taken, "{written:?}");
        let record = request_record(&w, &wallet, &request).await;
        assert!(record.manual_only && record.proof.is_some());
    }
}

#[tokio::test]
async fn test_over_a_delete_unopened_pays_nothing_automatically() {
    for deleted in [None, Some("request"), Some("period")] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let (request, _) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
        let mut period = ActivityRecord::new(ActivitySide::Payer, request.payee);
        period.request_hash = Some(request.request_hash);
        period.billing_period = Some(january());
        let of_the_period = period_natural(&request, january());
        write_payer_record(&mut wallet, &of_the_period, &period).await;
        let of_the_request = natural_key::request_record(&request.payee, &request.request_hash);
        let natural = match deleted {
            Some("request") => Some(&of_the_request),
            Some(_) => Some(&of_the_period),
            None => None,
        };
        if let Some(natural) = natural {
            deleted_unopened(&w.alice, &mut wallet, Collection::PayerActivity, natural).await;
        }
        let paid = by_policy(&mut wallet, &request, january()).await;
        assert_eq!(is_paid(&paid), deleted.is_none(), "{deleted:?}: {paid:?}");
        assert_eq!(is_manual_only(&paid), deleted.is_some(), "{paid:?}");
        assert_eq!(executions(&w), u64::from(deleted.is_none()));
    }
}

/// An app that never held the record has no copy the delete could be over: it holds a value it
/// can't open. That may be a payment or a delete, so nothing is paid on it, by hand either, and no
/// message about it is taken in. Once the key comes it reads the delete, takes in what waited, and
/// pays by hand alone, over the doubt.
#[tokio::test]
async fn test_over_a_delete_unopened_in_an_app_without_a_copy_waits_for_the_key() {
    for recurring in [false, true] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut laptop = w.wallet("laptop").await;
        let mut shop = w.shop().await;
        let (sent, once) = signed(&w, one_time(&w));
        let (request, natural) = if recurring {
            let (request, _) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
            finish_listing(&mut laptop).await;
            let mut period = ActivityRecord::new(ActivitySide::Payer, request.payee);
            period.request_hash = Some(request.request_hash);
            period.billing_period = Some(january());
            let natural = period_natural(&request, january());
            write_payer_record(&mut wallet, &natural, &period).await;
            (request, natural)
        } else {
            shop.app_mut().invite(&w.alice_id()).await.unwrap();
            w.deliver(&w.bob, "shop", &w.alice, &[wallet.app_id()], &sent);
            wallet.receive(None).await.unwrap();
            w.clock.advance_ms(MOVED_AFTER_MS);
            let natural = natural_key::request_record(&once.payee, &once.request_hash);
            (once, natural)
        };
        moved_some(&mut wallet, Collection::PayerHistory).await;
        let activity = Collection::PayerActivity;
        let target = deleted_unopened(&w.alice, &mut wallet, activity, &natural).await;
        let epoch = w.alice.dispatch().identity_doc().unwrap().data_epoch();
        keys_from(&w.alice, &laptop, epoch);
        if !recurring {
            // The shop sends it again.
            w.deliver(&w.bob, "shop", &w.alice, &[laptop.app_id()], &sent);
        }
        for _ in 0..2 {
            laptop.receive(None).await.unwrap();
        }
        let unopened = held(&laptop, &target).await;
        let content = &unopened.content;
        assert!(
            matches!(content, RecordContent::Unreadable(_)),
            "{content:?}"
        );
        assert!(!unopened.not_taken && !unopened.may_be_deleted);
        let options = PayOptions::default;
        if recurring {
            let automatic = by_policy(&mut laptop, &request, january()).await;
            let by_hand = by_user(&mut laptop, &request, january(), options()).await;
            for paid in [automatic, by_hand] {
                let refused = paid.as_ref().err().and_then(PaykitError::refusal);
                let waits = Refusal::NotNow(paykit_sdk::NotNowReason::ValueAwaitsKey);
                assert_eq!(refused, Some(&waits), "{paid:?}");
            }
        } else {
            assert!(laptop.requests().await.unwrap().is_empty());
            assert!(pay(&mut laptop, &request, options()).await.is_err());
        }
        assert_eq!(executions(&w), 0);

        keys_from(&w.alice, &laptop, 1);
        laptop.receive(None).await.unwrap();
        let paid = if recurring {
            let automatic = by_policy(&mut laptop, &request, january()).await;
            moved_doubt(&automatic);
            assert_eq!(held(&laptop, &target).await.content, RecordContent::Deleted);
            by_user(&mut laptop, &request, january(), options()).await
        } else {
            // The request that waited opens the record again.
            assert!(as_listed(&laptop, &request).await.manual_only);
            pay(&mut laptop, &request, options()).await
        };
        moved_doubt(&paid);
        assert_eq!(executions(&w), 0);
    }
}

/// What the app receives behind a delete it can't open is kept, and nothing written. Once the key
/// comes the delete is one as any other, and the message goes into the record once that is back.
/// Where the key never comes it is given up after its 30 days, the host told, but a cancellation
/// still refuses each payment, and nobody is told of a receipt that confirmed the app's own payment.
#[tokio::test]
async fn test_over_a_delete_unopened_messages_wait_for_the_record_or_their_30_days() {
    for (message, key_comes) in [
        ("cancellation", true),
        ("cancellation", false),
        ("receipt", true),
        ("receipt", false),
        ("proof", true),
        ("proof", false),
    ] {
        let told = format!("{message} {key_comes}");
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        shop.app_mut().invite(&w.alice_id()).await.unwrap();
        let request = request_from(&mut shop, w.alice_id(), one_time(&w)).await;
        wallet.receive(None).await.unwrap();
        let natural = natural_key::request_record(&request.payee, &request.request_hash);
        let sale = shop.payee_activity().await.unwrap()[0].record;
        let to_the_payee = message == "proof";
        if message == "receipt" {
            let paid = pay(&mut wallet, &request, PayOptions::default()).await;
            assert!(is_paid(&paid), "{paid:?}");
            shop.receive(None).await.unwrap();
        }
        let (signer, side) = match to_the_payee {
            true => (&w.bob, Collection::PayeeActivity),
            false => (&w.alice, Collection::PayerActivity),
        };
        let app = if to_the_payee { &mut shop } else { &mut wallet };
        let target = deleted_unopened(signer, app, side, &natural).await;
        let copy = held(app, &target).await;
        let copy = copy.content.value().unwrap().to_vec();
        let key = app.app().record_key(&target).unwrap();
        let delete = signer.dispatch().record(&key).unwrap().revision;
        match message {
            "cancellation" => drop(shop.cancel_sent_request(&sale, None).await.unwrap()),
            "receipt" => drop(shop.confirm_payment(&sale).await.unwrap()),
            _ => {
                let paid = pay(&mut wallet, &request, PayOptions::default()).await;
                assert!(is_paid(&paid), "{paid:?}");
            }
        }
        let app = if to_the_payee { &mut shop } else { &mut wallet };
        // A payment sends its acceptance too, and a cancellation is kept apart.
        let (place, waiting) = match message {
            "cancellation" => ("kc/", 1),
            "receipt" => ("pr/", 1),
            _ => ("pr/", 2),
        };
        for _ in 0..2 {
            app.receive(None).await.unwrap();
            assert_eq!(kept(app, place).await.len(), waiting, "{told}");
        }
        let current = signer.dispatch().record(&key).unwrap().revision;
        assert_eq!(current, delete, "{told}");
        if !key_comes {
            w.clock.advance_ms(paykit_sdk::KEPT_MESSAGE_MS + DAY_MS);
            app.receive(None).await.unwrap();
            if message == "cancellation" {
                // Never given up while the app holds the request: it stops each payment.
                let paid = pay(app, &request, PayOptions::default()).await;
                let refused = paid.as_ref().err().and_then(PaykitError::refusal);
                assert_eq!(refused, Some(&Refusal::Cancelled));
                continue;
            }
            assert!(kept(app, place).await.is_empty(), "{told}");
            let notices = app.notices().await.unwrap();
            let given_up = |n: &&paykit_sdk::Notice| n.kind == NoticeKind::MessageGivenUp;
            let given_up = notices.iter().filter(given_up).count();
            let of_no_use = if message == "receipt" { 0 } else { waiting };
            assert_eq!(given_up, of_no_use, "{told}: {notices:?}");
            continue;
        }
        keys_from(signer, app, 1);
        app.receive(None).await.unwrap();
        assert!(held(app, &target).await.deleted, "{told}");
        assert_eq!(kept(app, place).await.len(), waiting, "{told}");
        if to_the_payee {
            credited_by_hand(app, &sale).await;
        } else {
            let op = app.app_mut().record_op(&target, Some(&copy), Vec::new());
            let batch = OpBatch::for_protocol("paykit").entry(op.await.unwrap());
            app.app_mut().submit_batch(batch).await.unwrap();
        }
        for _ in 0..2 {
            app.receive(None).await.unwrap();
        }
        assert!(kept(app, place).await.is_empty(), "{told}");
        let placed = held(app, &target).await;
        assert!(!placed.deleted && !placed.not_taken, "{told}: {placed:?}");
        match message {
            "cancellation" => {
                let record = request_record(&w, &wallet, &request).await;
                assert!(record.cancellation.is_some());
            }
            "receipt" => {
                let record = request_record(&w, &wallet, &request).await;
                assert!(record.receipt.is_some());
            }
            _ => {
                let shown = shop.payee_activity().await.unwrap();
                assert_eq!(shown[0].status, PayeeStatus::Receipted);
            }
        }
    }
}

/// The user says that a payment left open was made, after its record moved: that settles the
/// claim and the app's own entry, and nothing is written into the record.
#[tokio::test]
async fn test_over_a_delete_payment_the_user_says_was_made_settles_without_its_record() {
    for (recurring, own) in [(false, true), (false, false), (true, true), (true, false)] {
        let told = format!("{recurring} {own}");
        let w = World::new();
        w.rail.set_declaration(idempotent_without_history());
        let mut wallet = w.wallet("wallet").await;
        let mut laptop = w.wallet("laptop").await;
        let mut shop = w.shop().await;
        let (request, attempt, natural) = if recurring {
            let (request, _) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
            w.rail.next(Behaviour::Hang);
            let options = PayOptions::default();
            let started = by_user(&mut wallet, &request, january(), options).await;
            let natural = period_natural(&request, january());
            (request, started.unwrap().attempt_id(), natural)
        } else {
            let draft = paid_after_failure::undated();
            let (request, attempt) = handed_off_with(&w, &mut wallet, &mut shop, draft).await;
            let natural = natural_key::request_record(&request.payee, &request.request_hash);
            (request, attempt, natural)
        };
        let obligation = wallet.payments().await.unwrap()[0].obligation;
        finish_listing(&mut laptop).await;
        let app = if own { &mut wallet } else { &mut laptop };
        app.receive(None).await.unwrap();
        let activity = Collection::PayerActivity;
        let target = moved_away(&w.alice, app, activity, &natural).await;
        let key = app.app().record_key(&target).unwrap();
        let delete = w.alice.dispatch().record(&key).unwrap().revision;
        if !own {
            // Another own app resolves an attempt only once it is orphaned.
            orphan(&w, app, &obligation, attempt).await;
        }
        let done = Resolution::Done;
        app.resolve_attempt(&obligation, attempt, done, UserConfirmed::new())
            .await
            .unwrap();
        let current = w.alice.dispatch().record(&key).unwrap().revision;
        assert_eq!(current, delete, "{told}");
        assert!(held(app, &target).await.deleted, "{told}");
        let claim = app
            .app_mut()
            .read_claim(&obligation)
            .await
            .unwrap()
            .unwrap();
        assert!(
            claim.view.status == ClaimStatus::Settled,
            "{told}: {claim:?}"
        );
        let options = PayOptions::default();
        let again = if recurring {
            by_user(app, &request, january(), options).await
        } else {
            pay(app, &request, options).await
        };
        let refused = again.as_ref().err().and_then(PaykitError::refusal);
        assert_eq!(refused, Some(&Refusal::AlreadyPaid), "{told}");
        if own {
            let payment = app.payments().await.unwrap().remove(0);
            assert_eq!(payment.stage, Stage::Finished, "{told}");
        }
    }
}

/// The same in an app that joined after the Dispatch forgot the delete: no record it holds names
/// the payment. That is a moved one's only once records were moved, and an error before.
#[tokio::test]
async fn test_over_a_delete_payment_the_user_says_was_made_settles_with_nothing_held() {
    for moved in [true, false] {
        let w = World::new();
        w.rail.set_declaration(idempotent_without_history());
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let draft = paid_after_failure::undated();
        let (request, attempt) = handed_off_with(&w, &mut wallet, &mut shop, draft).await;
        let obligation = wallet.payments().await.unwrap()[0].obligation;
        let natural = natural_key::request_record(&request.payee, &request.request_hash);
        let activity = Collection::PayerActivity;
        let target = moved_away(&w.alice, &mut wallet, activity, &natural).await;
        let key = wallet.app().record_key(&target).unwrap();
        w.alice.dispatch().drop_record(&key).unwrap();
        if moved {
            moved_some(&mut wallet, Collection::PayerHistory).await;
        }
        let mut tablet = w.wallet("tablet").await;
        finish_listing(&mut tablet).await;
        assert!(tablet.app().shared_record(&key).await.unwrap().is_none());
        orphan(&w, &mut tablet, &obligation, attempt).await;
        let sure = UserConfirmed::new();
        let done = tablet
            .resolve_attempt(&obligation, attempt, Resolution::Done, sure)
            .await;
        let claim = tablet.app_mut().read_claim(&obligation).await.unwrap();
        let settled = claim.unwrap().view.status == ClaimStatus::Settled;
        assert_eq!(settled, moved);
        assert!(w.alice.dispatch().record(&key).is_none(), "{moved}");
        if moved {
            done.unwrap();
        } else {
            let refused = done.as_ref().err().and_then(PaykitError::refusal);
            assert!(matches!(refused, Some(Refusal::RecordHeld(_))), "{done:?}");
        }
    }
}

/// The app knows that the subscription's record is gone. Meanwhile another own app wrote it back
/// and it was moved again, so the Dispatch has a delete: the payment that writes the record back
/// meets that once.
#[tokio::test]
async fn test_over_a_delete_subscription_moved_again_unseen_is_paid_at_the_second_try() {
    let w = World::new();
    let (mut wallet, _shop, request, _) = on_day_75(&w, true, false).await;
    let natural = natural_key::request_record(&request.payee, &request.request_hash);
    let activity = Collection::PayerActivity;
    let target = moved_away(&w.alice, &mut wallet, activity, &natural).await;
    let copy = held(&wallet, &target).await;
    w.alice.dispatch().drop_record(&copy.key).unwrap();
    reconcile_listed(&mut wallet).await;
    let paid = by_user(&mut wallet, &request, february(), PayOptions::default()).await;
    let over = moved_doubt(&paid);
    let mover = w.alice.identity().app_keys("mover");
    let app = wallet.app();
    let scope = target.collection.policy.read_scope.as_str();
    let epoch = app.data_epoch();
    let scope_key = app.scope_key(epoch, scope).unwrap();
    let collection = app.collection_id(&target.collection.name);
    let blinded_key = app.naming_key().record_blind(&collection, &natural);
    for value in [copy.content.value().unwrap(), &[]] {
        let current = w.alice.dispatch().record(&copy.key);
        let sealed = SealedValue::seal(&scope_key, &w.alice_id(), epoch, scope, &copy.key, value);
        let put = OpKind::RecordPut(RecordPut {
            key: copy.key,
            collection,
            policy: target.collection.policy.clone(),
            expected_version: current.map_or(RecordVersion::NONE, |record| record.state.version),
            value_sealed: sealed.unwrap(),
            id_inputs: IdInputs { blinded_key },
        });
        w.alice.dispatch().app_op(&mover, put).unwrap();
    }
    let first = by_user(&mut wallet, &request, february(), over.clone()).await;
    assert!(matches!(first, Err(PaykitError::Conflict(_))), "{first:?}");
    let second = by_user(&mut wallet, &request, february(), over).await;
    assert!(is_paid(&second), "{second:?}");
    assert_eq!(executions(&w), 1);
}
