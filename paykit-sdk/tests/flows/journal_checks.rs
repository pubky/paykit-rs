//! What a payment checks of the journal (Paykit spec 7.2): the entries of its own obligation
//! in full, their messages' signatures included, found by their rows (`journal_rows.rs`), and
//! no other. So a payment never verifies the earlier payments again. The list of the payments
//! verifies an entry's signatures once for the bytes it shows, the list of the requests only
//! those of a payment still open, and a resume only where it does something about the
//! payment. The signed app record of a payment to a public endpoint is verified as the
//! messages are.

use paykit_lib::AttemptId;
use paykit_sdk::rail::Behaviour;
use paykit_sdk::{PayOptions, PayOutcome, Paykit, PaykitConfig, RequestRef, RequestStatus, Stage};
use pubky_dispatch_client::app::LocalWrite;
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_core::claims::RECONCILIATION_MS;
use pubky_dispatch_core::enc::{b64, unb64};
use pubky_dispatch_core::records::{AppRecordBody, DAY_MS};
use serde_json::Value;

use crate::common::{draft, request_from, store, World};
use crate::list_reads::ReadStore;
use crate::local_state::{corrupt, held, held_json, journal, put};
use crate::period_payments::{
    by_user, february, january, monthly, pays_february, period_key, period_record, restored,
    subscribed_to,
};
use crate::public::{public_to_bob, publish, tip_jar};

/// The signatures an entry of a request paid keeps: those of the certificates of its request
/// and of its destination's carrier.
const SIGNATURES: [&str; 2] = ["/d/request/cert/sig", "/d/carrier/cert/sig"];

/// The signature an entry of a payment to a public endpoint keeps: that of the app record its
/// destination comes from.
const RECORD_SIGNATURE: &str = "/d/carrier_record/sig";

/// Alice's wallet, and bob's shop with a public endpoint and no private one. The wallet holds
/// a request of the shop's, whose list reads what the wallet keeps of its payments.
async fn public(w: &World) -> (Paykit, Paykit) {
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    publish(w, tip_jar(), Some(w.clock.now_ms() + 60 * DAY_MS));
    requests(w, &mut wallet, &mut shop, 1).await;
    (wallet, shop)
}

async fn pay_public(w: &World, wallet: &mut Paykit) -> PayOutcome {
    let paid = wallet.pay_without_request(public_to_bob(w)).await;
    paid.outcome.unwrap()
}

#[tokio::test]
async fn test_journal_checks_lists_verify_no_app_record_of_a_payment_that_is_over() {
    // The entry is looked at by the list of the requests, a resume and another payment, which
    // goes on. What shows the payment, and what deletes its entry, verifies the record.
    let w = World::new();
    let (mut wallet, _shop) = public(&w).await;
    let over = pay_public(&w, &mut wallet).await;
    assert!(matches!(over, PayOutcome::Paid { .. }), "{over:?}");
    let key = journal(&over.attempt_id());
    let entry = held_json(&wallet, &key).await;
    let shown = wallet.requests().await.unwrap();
    let resumed = wallet.resume_payments().await.unwrap();
    let start = wallet.journal_checks();
    put(&mut wallet, &key, &forged(&entry, RECORD_SIGNATURE)).await;
    assert_eq!(wallet.requests().await.unwrap(), shown);
    assert_eq!(wallet.resume_payments().await.unwrap(), resumed);
    assert_eq!(wallet.journal_checks(), start);
    let another = pay_public(&w, &mut wallet).await;
    assert!(matches!(another, PayOutcome::Paid { .. }), "{another:?}");
    let error = wallet.payments().await.unwrap_err();
    assert!(corrupt(&error), "{error:?}");
    w.clock.advance_ms(DAY_MS + RECONCILIATION_MS + 1_000);
    wallet.receive(None).await.unwrap();
    assert_resume_stopped(&w, &mut wallet, "pruning").await;
    put(&mut wallet, &key, &entry).await;
    wallet.resume_payments().await.unwrap();
    assert!(held(&wallet, &key).await.is_none());
}

#[tokio::test]
async fn test_journal_checks_app_record_that_isnt_the_payees_is_a_corrupt_store() {
    // Read, not verified: a record that doesn't read, or that is another identity's, is a
    // corrupt store for the lists and a resume, also of a payment that is over.
    let w = World::new();
    let (mut wallet, _shop) = public(&w).await;
    let over = pay_public(&w, &mut wallet).await;
    let key = journal(&over.attempt_id());
    let entry = held_json(&wallet, &key).await;
    let kept = entry.pointer("/d/carrier_record/body").unwrap();
    let body = unb64(kept.as_str().unwrap()).unwrap();
    let mut others: AppRecordBody = serde_json::from_slice(&body).unwrap();
    others.identity = w.carol_id();
    let others = serde_json::to_vec(&others).unwrap();
    assert_ne!(others, body);
    for (body, why) in [
        (others, "another identity's"),
        (body[1..].to_vec(), "unreadable"),
    ] {
        let mut damaged = entry.clone();
        *damaged.pointer_mut("/d/carrier_record/body").unwrap() = Value::from(b64(&body));
        put(&mut wallet, &key, &damaged).await;
        let error = wallet.requests().await.unwrap_err();
        assert!(corrupt(&error), "{why}: {error:?}");
        assert_resume_stopped(&w, &mut wallet, why).await;
        let error = wallet.payments().await.unwrap_err();
        assert!(corrupt(&error), "{why}: {error:?}");
    }
    put(&mut wallet, &key, &entry).await;
    wallet.requests().await.unwrap();
    wallet.resume_payments().await.unwrap();
    assert_eq!(wallet.payments().await.unwrap().len(), 1);
}

#[tokio::test]
async fn test_journal_checks_app_record_of_an_open_payment_verified_before_it_is_used() {
    // The list of the requests, a resume, before it asks the method or pays again, and a
    // restore each refuse an open payment whose record doesn't verify.
    let w = World::new();
    let (mut wallet, _shop) = public(&w).await;
    w.rail.next(Behaviour::Hang);
    let pending = pay_public(&w, &mut wallet).await;
    assert!(matches!(pending, PayOutcome::Pending { .. }), "{pending:?}");
    let attempt = pending.attempt_id();
    let key = journal(&attempt);
    let entry = held_json(&wallet, &key).await;
    let asked = w.rail.lookups_asked(&attempt);
    put(&mut wallet, &key, &forged(&entry, RECORD_SIGNATURE)).await;
    let error = wallet.requests().await.unwrap_err();
    assert!(corrupt(&error), "{error:?}");
    assert_resume_stopped(&w, &mut wallet, "a repeat").await;
    assert_eq!(w.rail.lookups_asked(&attempt), asked);
    // The backup itself, or the restore from it, refuses the entry.
    if let Ok(backup) = wallet.backup().await {
        let restored = Paykit::restore(
            w.env(&w.alice, store()),
            PaykitConfig::default(),
            &backup,
            std::sync::Arc::clone(&w.rail) as std::sync::Arc<dyn paykit_sdk::Rail>,
            w.timer(),
        )
        .await;
        assert!(restored.is_err());
    }
    put(&mut wallet, &key, &entry).await;
    w.rail.settle(&attempt, true);
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        resumed.iter().any(|told| paid(told, attempt)),
        "{resumed:?}"
    );
}

/// `count` requests of bob's, received by alice's wallet.
async fn requests(
    w: &World,
    wallet: &mut Paykit,
    shop: &mut Paykit,
    count: usize,
) -> Vec<RequestRef> {
    let mut requests = Vec::new();
    for _ in 0..count {
        requests.push(request_from(shop, w.alice_id(), draft("1", w.clock.now_ms())).await);
    }
    wallet.receive(None).await.unwrap();
    requests
}

/// Pay `request`, the payment method refusing it: its entry is finished, and the request can
/// be paid again.
async fn refused(w: &World, wallet: &mut Paykit, request: &RequestRef) -> AttemptId {
    w.rail.next(Behaviour::Refuse);
    let failed = pay(wallet, request).await.unwrap();
    assert!(matches!(failed, PayOutcome::Failed { .. }), "{failed:?}");
    failed.attempt_id()
}

async fn pay(wallet: &mut Paykit, request: &RequestRef) -> paykit_sdk::Result<PayOutcome> {
    wallet
        .pay_request(request, PayOptions::default())
        .await
        .outcome
}

/// Pay `request` over a journal that stops it: refused as a corrupt store, with nothing
/// handed to the payment method.
async fn assert_stopped(w: &World, wallet: &mut Paykit, request: &RequestRef, why: &str) {
    let before = w.rail.all_pay_calls();
    let error = pay(wallet, request).await.unwrap_err();
    assert!(corrupt(&error), "{why}: {error:?}");
    assert_eq!(w.rail.all_pay_calls(), before, "{why}");
}

/// `entry` with the signature at `at` changed in one byte, everything else as it was.
fn forged(entry: &Value, at: &str) -> Value {
    let mut entry = entry.clone();
    let sig = entry.pointer_mut(at).unwrap();
    let mut bytes = unb64(sig.as_str().unwrap()).unwrap();
    bytes[0] ^= 1;
    *sig = Value::String(b64(&bytes));
    entry
}

/// The journal's first and last entry, in the order a scan reads them.
fn ends(attempts: &[AttemptId]) -> [AttemptId; 2] {
    let mut sorted = attempts.to_vec();
    sorted.sort_by_key(journal);
    [sorted[0], sorted[sorted.len() - 1]]
}

#[tokio::test]
async fn test_journal_checks_bad_signature_of_the_obligation_stops_its_payment() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = requests(&w, &mut wallet, &mut shop, 1).await[0];
    let earlier = refused(&w, &mut wallet, &request).await;
    let entry = held_json(&wallet, &journal(&earlier)).await;
    for at in SIGNATURES {
        put(&mut wallet, &journal(&earlier), &forged(&entry, at)).await;
        assert_stopped(&w, &mut wallet, &request, at).await;
    }
    put(&mut wallet, &journal(&earlier), &entry).await;
    let paid = pay(&mut wallet, &request).await.unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
}

#[tokio::test]
async fn test_journal_checks_bad_signature_of_another_request_stops_only_its_own_payment() {
    for at in SIGNATURES {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let [other, request] = requests(&w, &mut wallet, &mut shop, 2).await[..] else {
            panic!("two requests");
        };
        let damaged = refused(&w, &mut wallet, &other).await;
        let entry = held_json(&wallet, &journal(&damaged)).await;
        put(&mut wallet, &journal(&damaged), &forged(&entry, at)).await;
        let paid = pay(&mut wallet, &request).await.unwrap();
        assert!(matches!(paid, PayOutcome::Paid { .. }), "{at}: {paid:?}");
        assert_stopped(&w, &mut wallet, &other, at).await;
    }
}

#[tokio::test]
async fn test_journal_checks_wrong_claim_stops_its_own_payment_and_a_resume() {
    // An entry that names a claim it doesn't pay is found by the row of the claim it was
    // written for: that one isn't paid again. Another request's payment doesn't read it.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let requests = requests(&w, &mut wallet, &mut shop, 3).await;
    let mut earlier = Vec::new();
    for request in &requests {
        earlier.push(refused(&w, &mut wallet, request).await);
    }
    let of = |at| &requests[earlier.iter().position(|a| *a == at).unwrap()];
    for (at, other) in std::iter::zip(ends(&earlier), ends(&earlier).into_iter().rev()) {
        let entry = held_json(&wallet, &journal(&at)).await;
        let other = held_json(&wallet, &journal(&other)).await;
        let mut wrong = entry.clone();
        wrong["d"]["obligation"] = other["d"]["obligation"].clone();
        assert_ne!(wrong, entry);
        // Whole entries of another attempt under this one's key are refused the same way.
        for damaged in [wrong, other] {
            put(&mut wallet, &journal(&at), &damaged).await;
            assert_stopped(&w, &mut wallet, of(at), "another claim").await;
            assert_resume_stopped(&w, &mut wallet, "another claim").await;
            let another = requests_paid(&w, &mut wallet, &mut shop).await;
            assert!(matches!(another, PayOutcome::Paid { .. }), "{another:?}");
        }
        put(&mut wallet, &journal(&at), &entry).await;
    }
    wallet.resume_payments().await.unwrap();
}

/// A new request of bob's, paid by alice's wallet.
async fn requests_paid(w: &World, wallet: &mut Paykit, shop: &mut Paykit) -> PayOutcome {
    let request = requests(w, wallet, shop, 1).await[0];
    pay(wallet, &request).await.unwrap()
}

#[tokio::test]
async fn test_journal_checks_unreadable_entry_stops_its_own_payment_and_a_resume() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let requests = requests(&w, &mut wallet, &mut shop, 3).await;
    let mut earlier = Vec::new();
    for request in &requests {
        earlier.push(refused(&w, &mut wallet, request).await);
    }
    let of = |at| &requests[earlier.iter().position(|a| *a == at).unwrap()];
    for at in ends(&earlier) {
        let key = journal(&at);
        let entry = held(&wallet, &key).await.unwrap();
        for damaged in [entry[..entry.len() - 1].to_vec(), Vec::new()] {
            put_bytes(&mut wallet, &key, damaged).await;
            assert_stopped(&w, &mut wallet, of(at), "unreadable").await;
            assert_resume_stopped(&w, &mut wallet, "unreadable").await;
            let another = requests_paid(&w, &mut wallet, &mut shop).await;
            assert!(matches!(another, PayOutcome::Paid { .. }), "{another:?}");
        }
        put_bytes(&mut wallet, &key, entry).await;
    }
    wallet.resume_payments().await.unwrap();
}

#[tokio::test]
async fn test_journal_checks_payments_verifies_only_changed_entries_again() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = requests(&w, &mut wallet, &mut shop, 1).await[0];
    let paid = pay(&mut wallet, &request).await.unwrap();
    let key = journal(&paid.attempt_id());
    let entry = held_json(&wallet, &key).await;
    let shown = wallet.payments().await.unwrap();
    let start = wallet.journal_checks();
    assert_eq!(wallet.payments().await.unwrap(), shown);
    assert_eq!(wallet.journal_checks(), start, "verified again unchanged");
    for at in SIGNATURES {
        put(&mut wallet, &key, &forged(&entry, at)).await;
        let error = wallet.payments().await.unwrap_err();
        assert!(corrupt(&error), "{at}: {error:?}");
    }
    let mut changed = entry.clone();
    changed["d"]["journaled_at_ms"] = Value::from(w.clock.now_ms() - 1);
    assert_ne!(changed, entry);
    put(&mut wallet, &key, &changed).await;
    let start = wallet.journal_checks();
    assert_eq!(wallet.payments().await.unwrap(), shown);
    assert_eq!(wallet.journal_checks(), start + 1, "other bytes");
}

#[tokio::test]
async fn test_journal_checks_payments_refuses_an_entry_damaged_before_it_was_shown() {
    for at in SIGNATURES {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let request = requests(&w, &mut wallet, &mut shop, 1).await[0];
        let paid = pay(&mut wallet, &request).await.unwrap();
        let key = journal(&paid.attempt_id());
        let entry = held_json(&wallet, &key).await;
        put(&mut wallet, &key, &forged(&entry, at)).await;
        let error = wallet.payments().await.unwrap_err();
        assert!(corrupt(&error), "{at}: {error:?}");
    }
}

#[tokio::test]
async fn test_journal_checks_one_payment_reads_only_its_own_entry() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let mut attempts = Vec::new();
    for request in requests(&w, &mut wallet, &mut shop, 2).await {
        attempts.push(refused(&w, &mut wallet, &request).await);
    }
    let shown = wallet.payments().await.unwrap();
    let shown_of = |attempt| shown.iter().find(|one| one.attempt_id == attempt).cloned();
    let [damaged, other] = attempts[..] else {
        panic!("two attempts");
    };
    let key = journal(&damaged);
    let entry = held_json(&wallet, &key).await;
    for at in SIGNATURES {
        put(&mut wallet, &key, &forged(&entry, at)).await;
        let error = wallet.payments().await.unwrap_err();
        assert!(corrupt(&error), "{at}: {error:?}");
        let error = wallet.payment(&damaged).await.unwrap_err();
        assert!(corrupt(&error), "{at}: {error:?}");
        let found = wallet.payment(&other).await.unwrap();
        assert!(found.is_some(), "{at}");
        assert_eq!(found, shown_of(other), "{at}");
    }
    put(&mut wallet, &key, &entry).await;
    let found = wallet.payment(&damaged).await.unwrap();
    assert_eq!(found, shown_of(damaged));
}

/// How many entries a payment checks in full whose request an earlier attempt failed to pay,
/// the wallet's payments listed before it or not.
async fn checked_by_a_second_attempt(listed: bool) -> u64 {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = requests(&w, &mut wallet, &mut shop, 1).await[0];
    refused(&w, &mut wallet, &request).await;
    if listed {
        assert_eq!(wallet.payments().await.unwrap().len(), 1);
    }
    let start = wallet.journal_checks();
    let paid = pay(&mut wallet, &request).await.unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    wallet.journal_checks() - start
}

#[tokio::test]
async fn test_journal_checks_payment_takes_no_entry_as_checked_by_a_list() {
    let checked = checked_by_a_second_attempt(false).await;
    assert!(checked > 0);
    assert_eq!(checked_by_a_second_attempt(true).await, checked);
}

/// Whether `told` says that the payment of `attempt` was made.
fn paid(told: &PayOutcome, attempt: AttemptId) -> bool {
    matches!(told, PayOutcome::Paid { attempt_id, .. } if *attempt_id == attempt)
}

/// Resume over a journal that stops it: a corrupt store, with nothing handed to the payment
/// method.
async fn assert_resume_stopped(w: &World, wallet: &mut Paykit, why: &str) {
    let before = w.rail.all_pay_calls();
    let error = wallet.resume_payments().await.unwrap_err();
    assert!(corrupt(&error), "{why}: {error:?}");
    assert_eq!(w.rail.all_pay_calls(), before, "{why}");
}

#[tokio::test]
async fn test_journal_checks_resume_only_looks_at_a_payment_that_is_over() {
    // Looked at by the first resume after it, and by no later one, which leaves a damaged
    // entry to whatever reads it: the lists, and its own payment.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = requests(&w, &mut wallet, &mut shop, 1).await[0];
    let paid = pay(&mut wallet, &request).await.unwrap();
    let key = journal(&paid.attempt_id());
    let entry = held_json(&wallet, &key).await;
    let mut wrong = entry.clone();
    wrong["d"]["obligation"] = Value::from(b64(&[7; 32]));
    put(&mut wallet, &key, &wrong).await;
    assert_resume_stopped(&w, &mut wallet, "another claim").await;
    put_bytes(&mut wallet, &key, Vec::new()).await;
    assert_resume_stopped(&w, &mut wallet, "unreadable").await;
    let start = wallet.journal_checks();
    put(&mut wallet, &key, &forged(&entry, SIGNATURES[0])).await;
    let resumed = wallet.resume_payments().await.unwrap();
    for at in SIGNATURES {
        put(&mut wallet, &key, &forged(&entry, at)).await;
        assert_eq!(wallet.resume_payments().await.unwrap(), resumed, "{at}");
        // The entry is left as it was: nothing takes it for checked.
        assert_eq!(held_json(&wallet, &key).await, forged(&entry, at));
    }
    assert_eq!(wallet.journal_checks(), start);
    put_bytes(&mut wallet, &key, Vec::new()).await;
    assert_eq!(wallet.resume_payments().await.unwrap(), resumed);
    let error = wallet.payments().await.unwrap_err();
    assert!(corrupt(&error), "{error:?}");
}

#[tokio::test]
async fn test_journal_checks_resume_stops_at_a_bad_signature_of_a_payment_still_open() {
    // Whatever stands beside it, and before the method is asked about it: the answer would
    // be taken for a payment the entry doesn't prove.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let requests = requests(&w, &mut wallet, &mut shop, 2).await;
    pay(&mut wallet, &requests[0]).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let pending = pay(&mut wallet, &requests[1]).await.unwrap();
    assert!(matches!(pending, PayOutcome::Pending { .. }), "{pending:?}");
    let attempt = pending.attempt_id();
    let key = journal(&attempt);
    let entry = held_json(&wallet, &key).await;
    w.rail.settle(&attempt, true);
    let asked = w.rail.lookups_asked(&attempt);
    for at in SIGNATURES {
        put(&mut wallet, &key, &forged(&entry, at)).await;
        assert_resume_stopped(&w, &mut wallet, at).await;
        assert_eq!(w.rail.lookups_asked(&attempt), asked, "{at}");
    }
    put(&mut wallet, &key, &entry).await;
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        resumed.iter().any(|told| paid(told, attempt)),
        "{resumed:?}"
    );
}

#[tokio::test]
async fn test_journal_checks_resume_stops_at_a_damaged_open_payment_before_it_works_on_any() {
    // The last open entry the journal lists is damaged: the resume does nothing about the
    // one before it either.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let mut open = Vec::new();
    for request in requests(&w, &mut wallet, &mut shop, 2).await {
        w.rail.next(Behaviour::Hang);
        let pending = pay(&mut wallet, &request).await.unwrap();
        assert!(matches!(pending, PayOutcome::Pending { .. }), "{pending:?}");
        w.rail.settle(&pending.attempt_id(), true);
        open.push(pending.attempt_id());
    }
    let [first, last] = ends(&open);
    let key = journal(&last);
    let entry = held_json(&wallet, &key).await;
    let asked = w.rail.lookups_asked(&first);
    for at in SIGNATURES {
        put(&mut wallet, &key, &forged(&entry, at)).await;
        assert_resume_stopped(&w, &mut wallet, at).await;
        assert_eq!(w.rail.lookups_asked(&first), asked, "{at}");
    }
    put(&mut wallet, &key, &entry).await;
    let resumed = wallet.resume_payments().await.unwrap();
    for attempt in open {
        assert!(
            resumed.iter().any(|told| paid(told, attempt)),
            "{resumed:?}"
        );
    }
}

#[tokio::test]
async fn test_journal_checks_resume_reads_a_failed_payment_in_full_before_asking_about_it() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = requests(&w, &mut wallet, &mut shop, 1).await[0];
    w.rail.next(Behaviour::Fail);
    let failed = pay(&mut wallet, &request).await.unwrap();
    assert!(matches!(failed, PayOutcome::Failed { .. }), "{failed:?}");
    let attempt = failed.attempt_id();
    let key = journal(&attempt);
    let entry = held_json(&wallet, &key).await;
    w.rail.complete_after_failure(&attempt);
    let asked = w.rail.lookups_asked(&attempt);
    for at in SIGNATURES {
        put(&mut wallet, &key, &forged(&entry, at)).await;
        assert_resume_stopped(&w, &mut wallet, at).await;
        assert_eq!(w.rail.lookups_asked(&attempt), asked, "{at}");
    }
    put(&mut wallet, &key, &entry).await;
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        resumed.iter().any(|told| paid(told, attempt)),
        "{resumed:?}"
    );
}

#[tokio::test]
async fn test_journal_checks_resume_reads_an_entry_in_full_before_pruning_it() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = requests(&w, &mut wallet, &mut shop, 1).await[0];
    let paid = pay(&mut wallet, &request).await.unwrap();
    let key = journal(&paid.attempt_id());
    let entry = held_json(&wallet, &key).await;
    w.clock.advance_ms(DAY_MS + RECONCILIATION_MS + 1_000);
    wallet.receive(None).await.unwrap();
    for at in SIGNATURES {
        put(&mut wallet, &key, &forged(&entry, at)).await;
        assert_resume_stopped(&w, &mut wallet, at).await;
        assert_eq!(held_json(&wallet, &key).await, forged(&entry, at));
    }
    put(&mut wallet, &key, &entry).await;
    wallet.resume_payments().await.unwrap();
    assert!(held(&wallet, &key).await.is_none());
}

/// Finish every other payment in journal order, starting and ending with a finished one.
async fn alternating(
    w: &World,
    wallet: &mut Paykit,
    shop: &mut Paykit,
    open: usize,
) -> Vec<AttemptId> {
    let mut attempts = Vec::new();
    for request in requests(w, wallet, shop, 2 * open + 1).await {
        w.rail.next(Behaviour::Hang);
        let pending = pay(wallet, &request).await.unwrap();
        assert!(matches!(pending, PayOutcome::Pending { .. }), "{pending:?}");
        attempts.push(pending.attempt_id());
    }
    attempts.sort_by_key(journal);
    for attempt in attempts.iter().step_by(2) {
        w.rail.settle(attempt, true);
    }
    wallet.resume_payments().await.unwrap();
    let listed = wallet.payments().await.unwrap();
    assert_eq!(listed.len(), attempts.len());
    for (i, payment) in listed.iter().enumerate() {
        assert_eq!(payment.attempt_id, attempts[i], "journal order at {i}");
        let stage = if i.is_multiple_of(2) {
            Stage::Finished
        } else {
            Stage::Paying
        };
        assert_eq!(payment.stage, stage, "journal entry {i}");
    }
    attempts
}

#[tokio::test]
async fn test_journal_checks_resume_drops_the_held_notice_of_a_payment_that_is_over() {
    // Under `paykit_pay` a payment is held without it no more, so its notice goes at the
    // next resume: kept before the call, or by the step of an open payment in the same
    // call (Paykit spec 3.1, 7.3).
    for during in [false, true] {
        let w = World::new();
        let reads = std::sync::Arc::new(ReadStore::default());
        let mut wallet = w.wallet_on("wallet", reads.clone()).await;
        let mut shop = w.shop().await;
        // The resume settles both open payments before it reads the notices.
        let attempts = alternating(&w, &mut wallet, &mut shop, 2).await;
        let [_, first, over, last, _] = attempts[..] else {
            panic!("expected a finished payment between two open ones");
        };
        let open = [first, last];
        let entry = held_json(&wallet, &journal(&over)).await;
        let key = format!("nt/{}/held_without_pay", over.to_text());
        let notice = serde_json::json!({ "v": entry["v"], "d": {
            "kind": "held_without_pay",
            "attempt_id": over.to_text(),
            "msg_id": null,
            "counterparty": b64(&w.bob_id()),
            "request_hash": null,
            "raised_at_ms": w.clock.now_ms(),
            "acknowledged": false,
        }});
        if during {
            let notice = serde_json::to_vec(&notice).unwrap();
            reads.keep_with_finished(key.clone(), notice);
        } else {
            put(&mut wallet, &key, &notice).await;
            assert_eq!(wallet.notices().await.unwrap().len(), 1);
        }
        for attempt in &open {
            w.rail.settle(attempt, true);
        }
        let resumed = wallet.resume_payments().await.unwrap();
        for attempt in open {
            assert!(resumed.iter().any(|told| paid(told, attempt)));
        }
        assert!(reads.kept_with_finished());
        assert!(held(&wallet, &key).await.is_none(), "during: {during}");
        assert!(wallet.notices().await.unwrap().is_empty());
    }
}

#[tokio::test]
async fn test_journal_checks_requests_only_looks_at_a_payment_that_is_over() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = requests(&w, &mut wallet, &mut shop, 1).await[0];
    let paid = pay(&mut wallet, &request).await.unwrap();
    let key = journal(&paid.attempt_id());
    let entry = held_json(&wallet, &key).await;
    let shown = wallet.requests().await.unwrap();
    assert_eq!(shown.entries[0].status, RequestStatus::Paid);
    let start = wallet.journal_checks();
    for at in SIGNATURES {
        put(&mut wallet, &key, &forged(&entry, at)).await;
        assert_eq!(wallet.requests().await.unwrap(), shown, "{at}");
    }
    assert_eq!(wallet.journal_checks(), start);
    let mut wrong = entry.clone();
    wrong["d"]["obligation"] = Value::from(b64(&[7; 32]));
    put(&mut wallet, &key, &wrong).await;
    let error = wallet.requests().await.unwrap_err();
    assert!(corrupt(&error), "another claim: {error:?}");
    put_bytes(&mut wallet, &key, Vec::new()).await;
    let error = wallet.requests().await.unwrap_err();
    assert!(corrupt(&error), "unreadable: {error:?}");
}

#[tokio::test]
async fn test_journal_checks_requests_refuses_a_bad_signature_of_a_payment_still_open() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = requests(&w, &mut wallet, &mut shop, 1).await[0];
    w.rail.next(Behaviour::Hang);
    let pending = pay(&mut wallet, &request).await.unwrap();
    assert!(matches!(pending, PayOutcome::Pending { .. }), "{pending:?}");
    let key = journal(&pending.attempt_id());
    let entry = held_json(&wallet, &key).await;
    let shown = wallet.requests().await.unwrap();
    for at in SIGNATURES {
        put(&mut wallet, &key, &forged(&entry, at)).await;
        let error = wallet.requests().await.unwrap_err();
        assert!(corrupt(&error), "{at}: {error:?}");
    }
    put(&mut wallet, &key, &entry).await;
    assert_eq!(wallet.requests().await.unwrap(), shown);
}

#[tokio::test]
async fn test_journal_checks_requests_shows_a_finished_period_whose_record_is_gone() {
    // The next period's attempt dropped January from the subscription's record (Paykit spec
    // 8.2, "Attempted periods"), and its own record is gone when a restore on another device
    // reads the records: only the finished journal entry names the period, which is shown
    // paid (Paykit spec 7.1, No new attempt once paid), its signatures not verified again.
    let w = World::new();
    let mut shop = w.shop().await;
    let mut wallet = w.wallet("wallet").await;
    let (request, _) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
    let paid = by_user(&mut wallet, &request, january(), PayOptions::default()).await;
    let paid = paid.unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    pays_february(&w, &mut wallet, &request).await;
    let backup = wallet.backup().await.unwrap();
    let record = period_key(&wallet, &request, january());
    drop(wallet);
    w.alice.dispatch().drop_record(&record).unwrap();
    let mut wallet = restored(&w, &backup).await;
    let read = period_record(&w, &wallet, &request, january()).await;
    assert!(read.is_none(), "{read:?}");
    let key = journal(&paid.attempt_id());
    let entry = held_json(&wallet, &key).await;
    assert_eq!(entry["d"]["stage"], "finished", "{entry}");
    put(&mut wallet, &key, &forged(&entry, SIGNATURES[0])).await;

    let start = wallet.journal_checks();
    let shown = wallet.requests().await.unwrap().entries;
    assert_eq!(wallet.journal_checks(), start);
    let [view] = shown.as_slice() else {
        panic!("one subscription: {shown:?}");
    };
    let shown: Vec<_> = view
        .periods
        .iter()
        .map(|period| (period.billing_period, period.paid))
        .collect();
    assert_eq!(shown, [(january(), true), (february(), true)]);
}

/// Put `value` at `key` of Paykit's state, as it is.
async fn put_bytes(app: &mut Paykit, key: &str, value: Vec<u8>) {
    app.app_mut()
        .protocol_commit(
            "paykit",
            &[LocalWrite::Put {
                key: key.as_bytes().to_vec(),
                value,
            }],
        )
        .await
        .unwrap();
}
