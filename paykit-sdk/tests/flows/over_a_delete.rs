//! A record that another own app deleted, as one that moved it to the Homeserver does (Paykit
//! spec 6.1). An app that holds a copy keeps it: a payer never pays on it automatically, and by
//! hand only over the doubt that it may already be paid. A message for it is kept, and nothing
//! written, since the record's file may hold more than the copy ("Joining"); a payee's user may
//! credit a kept proof by hand. An app that holds none opens a request's record again for payment
//! by hand only, whatever its date ("A request that arrives").

use paykit_lib::collections::Collection;
use paykit_lib::derive::natural_key;
use paykit_lib::history::MOVED_AFTER_MS;
use paykit_lib::records::{ActivityRecord, ActivitySide};
use paykit_sdk::rail::Behaviour;
use paykit_sdk::{
    PayOptions, PayOutcome, PayeeStatus, Paykit, PaykitError, ReceiptDetails, Refusal,
    RequestStatus, Stage, UserConfirmed,
};
use pubky_dispatch_client::app::{
    Collection as DispatchCollection, RecordContent, RecordTarget, SharedRecord,
};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::testing::{AppSpec, TestSigner};
use pubky_dispatch_core::claims::MAX_CLAIM_AGE_MS;
use pubky_dispatch_core::ops::{IdInputs, OpKind, RecordPut};
use pubky_dispatch_core::records::DAY_MS;
use pubky_dispatch_core::sealed::SealedValue;

use crate::common::{as_listed, endpoint, finish_listing, request_from, World};
use crate::credit_once::selling;
use crate::not_here::{is_paid, moved_doubt, on_day_75, one_time, pay, sent_again, signed, Paid};
use crate::paid_after_failure::{self, handed_off_with, holds, renew_all};
use crate::period_payments::{
    by_policy, by_user, details, february, january, march, monthly, period_natural, period_record,
    request_record, subscribed_to, write_payer_record,
};
use crate::periods::period_proof;
use crate::protected_records::inject_proved_delete;
use crate::provider_loss::executions;
use crate::publishing::pays;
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

/// Another own app of `signer`'s deletes the record `app` holds at `natural`, and `app` reads
/// the delete.
async fn moved_away(
    signer: &TestSigner,
    app: &mut Paykit,
    collection: Collection,
    natural: &[u8],
) -> RecordTarget {
    moved_away_by("mover", signer, app, collection, natural).await
}

/// [`moved_away`], by the own app named `mover`, which the identity doesn't have yet.
async fn moved_away_by(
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
    let w = World::new();
    let (mut wallet, _shop, request) = sent_again(&w, one_time(&w), 0, false).await;
    wallet.receive(None).await.unwrap();
    let paid = pay(&mut wallet, &request, PayOptions::default()).await;
    assert!(is_paid(&paid), "{paid:?}");
    let natural = natural_key::request_record(&request.payee, &request.request_hash);
    moved_away(&w.alice, &mut wallet, Collection::PayerActivity, &natural).await;
    assert_eq!(
        as_listed(&wallet, &request).await.status,
        RequestStatus::Paid
    );
    let refused = pay(&mut wallet, &request, PayOptions::default()).await;
    let refused = refused.as_ref().err().and_then(PaykitError::refusal);
    assert_eq!(refused, Some(&Refusal::AlreadyPaid));
    assert_eq!(executions(&w), 1);
}

/// An app finds its own payment made after the record moved. It keeps that to itself: it shows
/// the request paid, sends the proof, makes no new attempt, and writes nothing into the record,
/// whose file may hold more. With `failed`, the method said first that the payment failed.
async fn own_payment_found_paid(failed: bool) {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let start = w.clock.now_ms();
    let (request, attempt) =
        handed_off_with(&w, &mut wallet, &mut shop, paid_after_failure::undated()).await;
    if failed {
        w.rail.settle(&attempt, false);
        let told = wallet.resume_payments().await.unwrap();
        assert!(matches!(told[..], [PayOutcome::Failed { .. }]), "{told:?}");
    }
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
    own_payment_found_paid(false).await;
}

#[tokio::test]
async fn test_over_a_delete_own_payment_found_paid_after_it_failed_is_kept_by_its_app() {
    own_payment_found_paid(true).await;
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
    assert!(held.is_none_or(|held| held.deleted || held.content == RecordContent::Deleted));
    let seen = ReceiptDetails::new().with_maybe_credited_confirmed(UserConfirmed::new());
    let receipt = shop.confirm_payment_with(record, seen).await.unwrap();
    assert!(receipt.is_some());
    let held = shop.app().shared_record(record).await.unwrap().unwrap();
    assert!(!held.deleted && held.content.value().is_some(), "{held:?}");
    assert_eq!(shop.confirm_payment(record).await.unwrap(), receipt);
}

#[tokio::test]
async fn test_over_a_delete_payees_late_proof_is_credited_only_by_hand() {
    // A request, or a Billing Period, whose request is here or was deleted too.
    for (recurring, request_deleted) in [(false, false), (true, false), (true, true)] {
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
        let target = moved_away(&w.bob, &mut shop, Collection::PayeeActivity, &natural).await;
        // The copy may lack a proof written since, so it isn't shown as unpaid.
        assert_eq!(shop.payee_activity().await.unwrap().left_out, 1);
        if request_deleted {
            let activity = Collection::PayeeActivity;
            moved_away_by("laptop", &w.bob, &mut shop, activity, &of_request).await;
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
            assert!(held(&shop, &target).await.deleted, "{recurring}");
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
        assert!(!held(&shop, &request_record).await.deleted);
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
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let (request, sale) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
    let until = january().ends_at;
    let first = details(january(), "lnbc1january", until);
    shop.send_period_details(&sale, first).await.unwrap();
    let natural = period_natural(&request, january());
    moved_away(&w.bob, &mut shop, Collection::PayeeActivity, &natural).await;
    let again = details(january(), "lnbc1again", until);
    let refused = shop.send_period_details(&sale, again).await.unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(Refusal::HeldForUser(_))),
        "{refused:?}"
    );
}

#[tokio::test]
async fn test_over_a_delete_list_is_not_used() {
    for moved in [true, false] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let version = paykit_lib::ListVersion::new(1, 1).unwrap();
        w.list_to_alice(&mut shop, &[wallet.app_id()], version)
            .await;
        wallet.receive(None).await.unwrap();
        if moved {
            let natural = natural_key::payment_list(&shop.identity(), &shop.app_id());
            moved_away(&w.alice, &mut wallet, Collection::PaymentLists, &natural).await;
        }
        assert_eq!(pays(&w, &mut wallet).await, !moved);
    }
}

#[tokio::test]
async fn test_over_a_delete_newer_list_is_used() {
    // It is written over the delete, also once the service has forgotten that.
    for forgotten in [false, true] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let [first, second] = [1, 2].map(|n| paykit_lib::ListVersion::new(1, n).unwrap());
        let to = [wallet.app_id()];
        w.list_to_alice(&mut shop, &to, first).await;
        wallet.receive(None).await.unwrap();
        let natural = natural_key::payment_list(&shop.identity(), &shop.app_id());
        let target = moved_away(&w.alice, &mut wallet, Collection::PaymentLists, &natural).await;
        if forgotten {
            let key = wallet.app().record_key(&target).unwrap();
            w.alice.dispatch().drop_record(&key).unwrap();
            crate::common::reconcile_listed(&mut wallet).await;
        }
        assert!(!pays(&w, &mut wallet).await, "{forgotten}");
        w.list_to_alice(&mut shop, &to, second).await;
        wallet.receive(None).await.unwrap();
        assert!(!held(&wallet, &target).await.deleted, "{forgotten}");
        assert!(pays(&w, &mut wallet).await, "{forgotten}");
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

/// Another own app of alice's deletes the record `wallet` holds at `natural`, sealed at a data
/// epoch whose key the wallet doesn't get: it can't tell yet that the write is a delete.
async fn deleted_unopened(w: &World, wallet: &mut Paykit, natural: &[u8]) -> RecordTarget {
    let target = target(Collection::PayerActivity, natural);
    let before = held(wallet, &target).await;
    w.alice.next_doc(|body| body.data_epoch += 1).unwrap();
    let epoch = w.alice.dispatch().identity_doc().unwrap().data_epoch();
    let app = wallet.app();
    let read_scope = target.collection.policy.read_scope.as_str();
    let collection = app.collection_id(&target.collection.name);
    let blinded_key = app.naming_key().record_blind(&collection, natural);
    let key = w.alice.identity().key().scope_key(epoch, read_scope);
    let sealed = SealedValue::seal(&key, &w.alice_id(), epoch, read_scope, &before.key, &[]);
    let mover = w.alice.identity().app_keys("mover");
    w.alice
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
    w.alice.dispatch().app_op(&mover, delete).unwrap();
    // The wallet gets the keys of the next epoch alone: it can write, but not open the delete.
    w.alice.next_doc(|body| body.data_epoch += 1).unwrap();
    let cert = wallet.app().cert().clone();
    crate::unrequested::store_bundle_from(w, wallet.app_id(), &cert, epoch + 1);
    wallet.receive(None).await.unwrap();
    let copy = held(wallet, &target).await;
    assert!(copy.not_taken && !copy.deleted && copy.content.value().is_some());
    target
}

/// A delete the app can't take yet doesn't show its copy as deleted, nor is the copy the record as
/// it is now: once its subject is old it isn't shown as open. Nothing is paid on it, by hand
/// either, until the key of the delete comes. It is then paid over the doubt of any delete.
#[tokio::test]
async fn test_over_a_delete_not_taken_yet_leaves_an_old_copy_in_doubt() {
    for (after_ms, shows) in [
        (0, RequestStatus::Open),
        (MOVED_AFTER_MS, RequestStatus::MayBePaid),
    ] {
        let w = World::new();
        let (mut wallet, _shop, request) = sent_again(&w, one_time(&w), 0, false).await;
        wallet.receive(None).await.unwrap();
        w.clock.advance_ms(after_ms);
        let natural = natural_key::request_record(&request.payee, &request.request_hash);
        let target = deleted_unopened(&w, &mut wallet, &natural).await;
        assert_eq!(as_listed(&wallet, &request).await.status, shows);
        let mut paid = pay(&mut wallet, &request, PayOptions::default()).await;
        if shows == RequestStatus::MayBePaid {
            paid = pay(&mut wallet, &request, moved_doubt(&paid)).await;
        }
        assert!(matches!(paid, Err(PaykitError::Conflict(_))), "{paid:?}");
        assert_eq!(executions(&w), 0);

        let cert = wallet.app().cert().clone();
        crate::unrequested::store_bundle_from(&w, wallet.app_id(), &cert, 1);
        wallet.receive(None).await.unwrap();
        assert!(held(&wallet, &target).await.deleted);
        let paid = pay(&mut wallet, &request, PayOptions::default()).await;
        let paid = pay(&mut wallet, &request, moved_doubt(&paid)).await;
        assert!(is_paid(&paid), "{paid:?}");
        assert_eq!(executions(&w), 1);
    }
}

#[tokio::test]
async fn test_over_a_delete_not_taken_yet_pays_nothing_automatically() {
    for deleted in [None, Some("request"), Some("period")] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let (request, _) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
        let mut period = ActivityRecord::new(ActivitySide::Payer, request.payee);
        period.request_hash = Some(request.request_hash);
        period.billing_period = Some(january());
        let natural = period_natural(&request, january());
        write_payer_record(&mut wallet, &natural, &period).await;
        let of_the_request = natural_key::request_record(&request.payee, &request.request_hash);
        match deleted {
            Some("request") => drop(deleted_unopened(&w, &mut wallet, &of_the_request).await),
            Some(_) => drop(deleted_unopened(&w, &mut wallet, &natural).await),
            None => {}
        }
        let paid = by_policy(&mut wallet, &request, january()).await;
        assert_eq!(is_paid(&paid), deleted.is_none(), "{deleted:?}: {paid:?}");
        assert_eq!(executions(&w), u64::from(deleted.is_none()));
    }
}
