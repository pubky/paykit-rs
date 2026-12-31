//! The own `identity.json` read beside the claim a payment is planned on (Paykit spec 4, 7.2,
//! 14): the claim is judged first, and a copy that can't be confirmed refuses the payment
//! after one wait for the Homeserver, before any attempt. The record of a Billing Period that the
//! wallet holds none of is read beside both, and judged before them.

use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::Arc;

use paykit_lib::derive::natural_key;
use paykit_sdk::rail::Behaviour;
use paykit_sdk::{
    AppScopes, PayOptions, PayOutcome, Paykit, PaykitError, PeriodPrice, Refusal, RequestRef,
    RequestStatus, UserConfirmed,
};
use pubky_dispatch_client::app::{Alarm, AppError, HomeserverReader, REVALIDATION_MS};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::error::TransportError;
use pubky_dispatch_client::testing::{Fault, TestHomeserver};
use pubky_dispatch_client::transport::BoxFuture;
use pubky_dispatch_core::records::{IdentityDoc, RemovedApp, IDENTITY_PATH};

use crate::common::{draft, endpoint, request_from, FinishRestore, ReadHook, World};
use crate::handoff_reads::records_path;
use crate::period_payments::{
    by_policy, by_user, january, monthly, period_key, period_obligation, request_record,
    subscribed_to, write_payer_record,
};

/// How long a request to a Homeserver that doesn't answer takes to fail.
const TIMEOUT_MS: u64 = 30_000;

/// Alice's Homeserver stops answering: each read of it takes [`TIMEOUT_MS`] and fails. Her
/// wallet's last confirmation is past its 60 s.
fn homeserver_silent(w: &World) {
    w.clock.advance_ms(REVALIDATION_MS);
    w.homeserver.set_down(true);
    w.homeserver
        .slow_reads(w.alice_id(), Arc::clone(&w.clock), TIMEOUT_MS);
}

/// The reads of alice's `identity.json`, the requests to her claims, and the time.
fn spent(w: &World) -> (u64, usize, u64) {
    let claims = w.router.log();
    let claims = claims.iter().filter(|line| line.contains("/claims/"));
    let reads = w.homeserver.identity_reads(&w.alice_id());
    (reads, claims.count(), w.clock.now_ms())
}

/// Bob's request for one payment, or his monthly subscription, which alice's wallet holds.
async fn owed(w: &World, wallet: &mut Paykit, recurring: bool) -> RequestRef {
    let mut shop = w.shop().await;
    if recurring {
        return subscribed_to(w, &mut shop, wallet, monthly()).await.0;
    }
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    request
}

async fn pay(
    wallet: &mut Paykit,
    request: &RequestRef,
    recurring: bool,
) -> Result<PayOutcome, PaykitError> {
    let options = PayOptions::default();
    let paid = if recurring {
        Box::pin(wallet.pay_period(request, &january(), options)).await
    } else {
        Box::pin(wallet.pay_request(request, options)).await
    };
    paid.outcome
}

#[tokio::test]
async fn test_own_identity_payment_already_made_told_with_a_silent_homeserver() {
    // Alice's phone paid, and her wallet hasn't read that yet: the claim says so, whatever her
    // Homeserver answers.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut phone = w.wallet("phone").await;
    let request = owed(&w, &mut wallet, false).await;
    phone.receive(None).await.unwrap();
    let paid = pay(&mut phone, &request, false).await.unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    homeserver_silent(&w);
    let before = spent(&w);
    let refused = pay(&mut wallet, &request, false).await.unwrap_err();
    assert_eq!(
        refused.refusal(),
        Some(&Refusal::AlreadyPaid),
        "{refused:?}"
    );
    let after = spent(&w);
    assert_eq!((after.0 - before.0, after.1 - before.1), (1, 1));
    assert_eq!(w.rail.all_executions().len(), 1);
}

#[tokio::test]
async fn test_own_identity_silent_homeserver_refused_after_one_timeout() {
    // Nothing holds the claim, so only the own identity.json stands in the way: it is asked
    // for once, beside the claim, and nothing is written.
    for recurring in [false, true] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let request = owed(&w, &mut wallet, recurring).await;
        homeserver_silent(&w);
        let before = spent(&w);
        let refused = pay(&mut wallet, &request, recurring).await.unwrap_err();
        assert!(
            matches!(refused.refusal(), Some(Refusal::IdentityUnavailable(_))),
            "recurring {recurring}: {refused:?}"
        );
        let after = spent(&w);
        assert_eq!(after.0 - before.0, 1, "recurring {recurring}");
        assert_eq!(after.1 - before.1, 1, "recurring {recurring}");
        assert_eq!(after.2 - before.2, TIMEOUT_MS, "recurring {recurring}");
        assert!(wallet.payments().await.unwrap().is_empty());
        assert!(w.rail.all_pay_calls().is_empty());
        // Once it answers again, the same call pays.
        w.homeserver.set_down(false);
        let paid = pay(&mut wallet, &request, recurring).await.unwrap();
        assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    }
}

#[tokio::test]
async fn test_own_identity_not_read_for_a_quote() {
    // A quote opens no attempt: it still answers while the Homeserver doesn't.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let recurrence = monthly().recurrence.unwrap();
    let draft = crate::conversion::priced(
        w.clock.now_ms(),
        &[("btc-lightning-bolt11", "lnbc1invoice")],
        &[("btc", "0.0000123456")],
    )
    .with_recurrence(recurrence);
    let (request, _) = subscribed_to(&w, &mut shop, &mut wallet, draft).await;
    homeserver_silent(&w);
    let before = spent(&w);
    let price = PeriodPrice::QuoteFor(endpoint("btc-lightning-bolt11"));
    let quoted = Box::pin(wallet.pay_period_automatically(&request, &january(), price)).await;
    let quote = crate::conversion::priced_of(&quoted.outcome.unwrap_err());
    assert_eq!(quote.request, request);
    let after = spent(&w);
    assert_eq!(after.0, before.0);
    assert_eq!(after.1 - before.1, 1);
}

/// Alice's Homeserver serves another body at the version her wallet holds.
pub(crate) fn publish_another_body(w: &World, wallet: &Paykit) {
    let mut body = wallet.app().own_identity().body().clone();
    body.data_epoch += 1;
    let other = IdentityDoc::sign(w.alice.identity().key(), body).unwrap();
    w.homeserver.publish(&other).unwrap();
}

#[tokio::test]
async fn test_own_identity_equivocating_stops_the_wallet_after_the_claim_is_judged() {
    for (made, recurring) in [(false, false), (true, false), (false, true), (true, true)] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut phone = w.wallet("phone").await;
        let request = owed(&w, &mut wallet, recurring).await;
        if made {
            phone.receive(None).await.unwrap();
            pay(&mut phone, &request, recurring).await.unwrap();
        }
        let paid = w.rail.all_executions().len();
        publish_another_body(&w, &wallet);
        let refused = pay(&mut wallet, &request, recurring).await.unwrap_err();
        if made {
            assert_eq!(refused.refusal(), Some(&Refusal::AlreadyPaid));
        } else {
            assert!(
                matches!(
                    refused,
                    PaykitError::Client(AppError::Alarm(Alarm::Equivocation { .. }))
                ),
                "{refused:?}"
            );
        }
        let alarm = wallet.app().alarm();
        assert!(matches!(alarm, Some(Alarm::Equivocation { .. })), "{made}");
        assert!(wallet.payments().await.unwrap().is_empty());
        assert_eq!(w.rail.all_executions().len(), paid);
    }
}

/// The `identity.json` by which alice's signer removed `wallet`.
fn removal_of(w: &World, wallet: &Paykit) -> IdentityDoc {
    let app_id = wallet.app_id();
    let mut body = wallet.app().own_identity().body().clone();
    body.version += 1;
    body.apps.retain(|listed| listed.app_id != app_id);
    body.removed.push(RemovedApp {
        app_id,
        distrust_from: w.clock.now_ms(),
    });
    IdentityDoc::sign(w.alice.identity().key(), body).unwrap()
}

#[tokio::test]
async fn test_own_identity_removing_the_wallet_opens_no_attempt() {
    // Alice's signer removed the wallet, which only her Homeserver shows so far.
    for recurring in [false, true] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let request = owed(&w, &mut wallet, recurring).await;
        w.homeserver.publish(&removal_of(&w, &wallet)).unwrap();
        // The wallet's copy of bob's identity.json is past its 10 minutes, so a payment that
        // goes on reads it.
        w.clock.advance_ms(11 * 60_000);
        let payee_reads = w.homeserver.identity_reads(&w.bob_id());
        let from = w.router.log().len();
        let refused = pay(&mut wallet, &request, recurring).await.unwrap_err();
        assert_eq!(
            refused.refusal(),
            Some(&Refusal::AppRemoved),
            "recurring {recurring}: {refused:?}"
        );
        // Told with the claim: nothing more is read for a payment the wallet can't make.
        assert_eq!(w.homeserver.identity_reads(&w.bob_id()), payee_reads);
        assert!(wallet.payments().await.unwrap().is_empty());
        assert!(w.rail.all_pay_calls().is_empty());
        // A Billing Period's removal is known before the deny list, too old by now, is read.
        let lists = asked(&w, from, "/allow");
        assert_eq!(lists, usize::from(!recurring), "recurring {recurring}");
    }
}

/// The reads of alice's Dispatch at a path holding `part`, from the request at `from` on.
pub(crate) fn asked(w: &World, from: usize, part: &str) -> usize {
    let log = w.router.log();
    let read = |line: &&String| line.starts_with("GET") && line.contains(part);
    log[from..].iter().filter(read).count()
}

/// Alice's Dispatch can't be reached for the next request at a path holding `part`.
pub(crate) fn unreachable(w: &World, part: &str) {
    w.alice.dispatch().fail_next(Fault::Unreachable {
        path: part.into(),
        after: 0,
    });
}

/// A part of the path of the record of `request`'s first Billing Period, as `wallet` keys it.
pub(crate) fn period_path(wallet: &Paykit, request: &RequestRef) -> String {
    records_path(&period_key(wallet, request, january()))
}

#[tokio::test]
async fn test_own_identity_paid_period_told_whatever_the_reads_beside_its_record_answer() {
    // Alice's phone paid January, and her wallet hasn't read that yet: the period's record says
    // so, though the claim or the own identity.json can't be read, or stops the wallet.
    for (claim_fails, homeserver) in [
        (true, "answers"),
        (false, "silent"),
        (true, "silent"),
        (false, "equivocates"),
        (true, "equivocates"),
    ] {
        for automatic in [false, true] {
            let case = format!("{claim_fails}, {homeserver}, automatic {automatic}");
            let w = World::new();
            let mut wallet = w.wallet("wallet").await;
            let mut phone = w.wallet("phone").await;
            let request = owed(&w, &mut wallet, true).await;
            phone.receive(None).await.unwrap();
            pay(&mut phone, &request, true).await.unwrap();
            match homeserver {
                "silent" => homeserver_silent(&w),
                "equivocates" => publish_another_body(&w, &wallet),
                _ => {}
            }
            if claim_fails {
                unreachable(&w, "/claims/");
            }
            let before = spent(&w);
            let refused = if automatic {
                by_policy(&mut wallet, &request, january()).await
            } else {
                pay(&mut wallet, &request, true).await
            };
            let refused = refused.unwrap_err();
            assert_eq!(refused.refusal(), Some(&Refusal::AlreadyPaid), "{case}");
            let after = spent(&w);
            assert_eq!((after.0 - before.0, after.1 - before.1), (1, 1), "{case}");
            assert!(wallet.payments().await.unwrap().is_empty(), "{case}");
            assert_eq!(w.rail.all_executions().len(), 1, "{case}");
        }
    }
}

/// Alice's Homeserver, which never answers one read of her `identity.json` once `lost` is set.
struct OneReadLost {
    inner: Arc<TestHomeserver>,
    alice: [u8; 32],
    lost: AtomicBool,
}

impl HomeserverReader for OneReadLost {
    fn get(
        &self,
        identity: [u8; 32],
        path: String,
        limit_ms: Option<u64>,
    ) -> BoxFuture<'_, Result<Option<Vec<u8>>, TransportError>> {
        if identity == self.alice && path == IDENTITY_PATH && self.lost.swap(false, SeqCst) {
            return Box::pin(std::future::pending());
        }
        self.inner.get(identity, path, limit_ms)
    }
}

#[tokio::test]
async fn test_own_identity_unanswered_beside_a_period_record_holds_up_nothing() {
    // Alice's Homeserver never answers the read made beside the period's record. What that record
    // decides is told without it: that her phone paid January, or that the record can't be read.
    // Where nobody paid, or over the phone's failed attempt, the payment goes on, and her
    // identity.json is read again before it: a wallet it shows removed opens no attempt, and any
    // other pays, over the phone's attempt once it has read what the phone wrote on the request.
    for case in ["paid", "unread", "unpaid", "failed", "failed and removed"] {
        let w = World::new();
        let store = crate::common::store();
        let mut wallet = w.wallet_on("wallet", Arc::clone(&store)).await;
        let mut phone = w.wallet("phone").await;
        let mut tablet = w.wallet("tablet").await;
        let request = owed(&w, &mut wallet, true).await;
        phone.receive(None).await.unwrap();
        tablet.receive(None).await.unwrap();
        let mut options = PayOptions::default();
        if case.starts_with("failed") {
            w.rail.next(Behaviour::Fail);
            let failed = pay(&mut phone, &request, true).await.unwrap();
            assert!(matches!(failed, PayOutcome::Failed { .. }), "{failed:?}");
            let shown = pay(&mut tablet, &request, true).await.unwrap_err();
            let Some(Refusal::MayBePaid {
                doubt: Some(doubt), ..
            }) = shown.refusal()
            else {
                panic!("{shown:?}");
            };
            options = options.with_may_be_paid_confirmed((**doubt).clone());
        } else if case != "unpaid" {
            pay(&mut phone, &request, true).await.unwrap();
        }
        let (app_id, removal) = (wallet.app_id(), removal_of(&w, &wallet));
        drop(wallet);
        let homeserver = Arc::new(OneReadLost {
            inner: Arc::clone(&w.homeserver),
            alice: w.alice_id(),
            lost: false.into(),
        });
        let mut env = w.env(&w.alice, store);
        env.homeserver = Arc::clone(&homeserver) as Arc<dyn HomeserverReader>;
        let mut wallet = Paykit::load(
            env,
            paykit_sdk::PaykitConfig::default(),
            app_id,
            Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
            w.timer(),
        )
        .await
        .unwrap();
        match case {
            "unread" => unreachable(&w, &period_path(&wallet, &request)),
            "failed and removed" => w.homeserver.publish(&removal).unwrap(),
            _ => {}
        }
        let (from, calls) = (w.router.log().len(), w.rail.all_pay_calls().len());
        let reads = w.homeserver.identity_reads(&w.alice_id());
        homeserver.lost.store(true, SeqCst);
        let answer = by_user(&mut wallet, &request, january(), options.clone());
        let answer = tokio::time::timeout(std::time::Duration::from_secs(5), answer).await;
        let answer = answer.expect(case);
        assert!(!homeserver.lost.load(SeqCst), "{case}: asked beside");
        if case == "unpaid" {
            let paid = answer.unwrap();
            assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
            assert_eq!(w.homeserver.identity_reads(&w.alice_id()), reads + 1);
            assert_eq!(w.rail.all_pay_calls().len(), calls + 1);
            continue;
        }
        if case == "failed" {
            assert!(
                matches!(answer, Err(PaykitError::Conflict(_))),
                "{answer:?}"
            );
            assert_eq!(w.homeserver.identity_reads(&w.alice_id()), reads + 1);
            wallet.receive(None).await.unwrap();
            let paid = by_user(&mut wallet, &request, january(), options).await;
            let paid = paid.unwrap();
            assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
            assert_eq!(w.rail.all_pay_calls().len(), calls + 1);
            continue;
        }
        let refused = answer.unwrap_err();
        let told = match case {
            "paid" => refused.refusal() == Some(&Refusal::AlreadyPaid),
            "unread" => matches!(refused.refusal(), Some(Refusal::DispatchUnavailable(_))),
            _ => refused.refusal() == Some(&Refusal::AppRemoved),
        };
        assert!(told, "{case}: {refused:?}");
        assert_eq!(
            asked(&w, from, &period_path(&wallet, &request)),
            1,
            "{case}"
        );
        assert!(wallet.payments().await.unwrap().is_empty(), "{case}");
        assert_eq!(w.rail.all_pay_calls().len(), calls, "{case}");
    }
}

#[tokio::test]
async fn test_own_identity_unread_period_record_told_before_an_unread_claim() {
    // Without the period's record nothing is known of the period, whatever the claim shows.
    for claim_fails in [false, true] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let request = owed(&w, &mut wallet, true).await;
        let path = period_path(&wallet, &request);
        unreachable(&w, &path);
        if claim_fails {
            unreachable(&w, "/claims/");
        }
        let from = w.router.log().len();
        let refused = pay(&mut wallet, &request, true).await.unwrap_err();
        assert!(
            matches!(refused.refusal(), Some(Refusal::DispatchUnavailable(_))),
            "{claim_fails}: {refused:?}"
        );
        assert_eq!(asked(&w, from, &path), 1, "{claim_fails}");
        assert_eq!(asked(&w, from, "/claims/"), 1, "{claim_fails}");
        assert!(wallet.payments().await.unwrap().is_empty());
        let paid = pay(&mut wallet, &request, true).await.unwrap();
        assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
        assert_eq!(w.rail.all_executions().len(), 1);
    }
}

/// Alice's wallet, restored from a backup that may lack a cancellation of the monthly
/// subscription it holds: it pays a period only once she confirms that (Paykit spec 7.2).
async fn held_after_restore(w: &World) -> (Paykit, RequestRef) {
    let mut wallet = w.wallet("wallet").await;
    let request = owed(w, &mut wallet, true).await;
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    let mut wallet = Paykit::restore(
        w.env(&w.alice, crate::common::store()),
        paykit_sdk::PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    crate::common::restore_with_unknown_cursor(&mut wallet).await;
    wallet.receive(None).await.unwrap();
    wallet.reconcile().await.unwrap();
    wallet.finish_restore().await.unwrap();
    (wallet, request)
}

#[tokio::test]
async fn test_own_identity_alarm_told_after_a_paid_period_and_before_a_hold() {
    // The restored wallet holds the subscription until alice confirms it, and the own
    // identity.json read beside the period's record and its claim stops the wallet. Alice isn't
    // asked to confirm a payment that can't go on: she is told that her phone paid january,
    // which only the claim shows, or else the alarm.
    for paid in [false, true] {
        let w = World::new();
        let mut phone = w.wallet("phone").await;
        let (mut wallet, request) = held_after_restore(&w).await;
        if paid {
            phone.receive(None).await.unwrap();
            w.rail.next(Behaviour::Hang);
            let attempt = pay(&mut phone, &request, true).await.unwrap().attempt_id();
            let obligation = period_obligation(&phone, january()).await;
            w.clock.advance_ms(4201 * 1000);
            let done = paykit_sdk::Resolution::Done;
            phone
                .resolve_attempt(&obligation, attempt, done, UserConfirmed::new())
                .await
                .unwrap();
        }
        publish_another_body(&w, &wallet);
        let calls = w.rail.all_pay_calls().len();
        let refused = pay(&mut wallet, &request, true).await.unwrap_err();
        if paid {
            assert_eq!(refused.refusal(), Some(&Refusal::AlreadyPaid));
        } else {
            assert!(
                matches!(
                    refused,
                    PaykitError::Client(AppError::Alarm(Alarm::Equivocation { .. }))
                ),
                "{refused:?}"
            );
        }
        let alarm = wallet.app().alarm();
        assert!(
            matches!(alarm, Some(Alarm::Equivocation { .. })),
            "paid {paid}: {alarm:?}"
        );
        assert_eq!(w.rail.all_pay_calls().len(), calls, "paid {paid}");
    }
}

#[tokio::test]
async fn test_own_identity_unread_claim_of_a_period_told_where_the_claim_is_judged() {
    // The claim read beside the period's record failed: what refuses the payment before the
    // claim is judged is told, and the failure once nothing else does.
    let w = World::new();
    let (mut wallet, request) = held_after_restore(&w).await;
    unreachable(&w, "/claims/");
    let from = w.router.log().len();
    let refused = pay(&mut wallet, &request, true).await.unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(Refusal::HeldAfterRestore { .. })),
        "{refused:?}"
    );
    assert_eq!(asked(&w, from, "/claims/"), 1);
    let confirmed = crate::common::over_hold(&wallet, &request).await;
    unreachable(&w, "/claims/");
    let unread = by_user(&mut wallet, &request, january(), confirmed.clone()).await;
    let unread = unread.unwrap_err();
    assert!(
        matches!(unread, PaykitError::Client(AppError::Transport(_))),
        "{unread:?}"
    );
    assert_eq!(asked(&w, from, "/claims/"), 2);
    assert!(wallet.payments().await.unwrap().is_empty());
    assert!(w.rail.all_pay_calls().is_empty());
    let paid = by_user(&mut wallet, &request, january(), confirmed).await;
    assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
}

#[tokio::test]
async fn test_own_identity_past_60s_since_a_periods_record_read_again() {
    // The deny list, too old, is read after the period's record, and its answer takes a minute:
    // the own identity.json confirmed beside the record is confirmed again, once.
    for down in [false, true] {
        let w = World::new();
        let reads = Arc::new(ReadHook::new(Arc::clone(&w.router)));
        let scopes = AppScopes::new().pay().build().unwrap();
        let store = crate::common::store();
        let mut wallet = w
            .join_through(
                &w.alice,
                "wallet",
                scopes,
                paykit_sdk::PaykitConfig::default(),
                store,
                reads.clone(),
            )
            .await;
        wallet.app_mut().invite(&w.bob_id()).await.unwrap();
        let request = owed(&w, &mut wallet, true).await;
        w.clock.advance_ms(11 * 60_000);
        let (clock, homeserver) = (Arc::clone(&w.clock), Arc::clone(&w.homeserver));
        reads.after_read("/allow", move || {
            clock.advance_ms(REVALIDATION_MS);
            homeserver.set_down(down);
        });
        let before = spent(&w);
        let outcome = pay(&mut wallet, &request, true).await;
        assert!(reads.fired());
        let after = spent(&w);
        assert_eq!(after.1 - before.1, 1);
        if down {
            let refused = outcome.unwrap_err();
            assert!(
                matches!(refused.refusal(), Some(Refusal::IdentityUnavailable(_))),
                "{refused:?}"
            );
            assert!(wallet.payments().await.unwrap().is_empty());
            assert!(w.rail.all_pay_calls().is_empty());
        } else {
            let paid = outcome.unwrap();
            assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
            assert_eq!(after.0 - before.0, 2);
        }
    }
}

#[tokio::test]
async fn test_own_identity_alarm_beside_a_periods_record_told_before_what_else_refuses() {
    // The own identity.json stopped the wallet: it doesn't ask the user to confirm the hold of a
    // payment it can't make, nor say that the period's record can't be read now.
    for record_fails in [false, true] {
        let w = World::new();
        let (mut wallet, request) = held_after_restore(&w).await;
        publish_another_body(&w, &wallet);
        if record_fails {
            unreachable(&w, &period_path(&wallet, &request));
        }
        let stopped = pay(&mut wallet, &request, true).await.unwrap_err();
        assert!(
            matches!(
                stopped,
                PaykitError::Client(AppError::Alarm(Alarm::Equivocation { .. }))
            ),
            "record_fails {record_fails}: {stopped:?}"
        );
        assert!(wallet.payments().await.unwrap().is_empty());
        assert!(w.rail.all_pay_calls().is_empty());
    }
}

#[tokio::test]
async fn test_own_identity_not_read_for_a_period_its_request_leaves_to_the_user() {
    // The request's record names an Allowance, so no app pays its periods by its own policy: only
    // the period's record is read, which decides what is told.
    for paid in [false, true] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut phone = w.wallet("phone").await;
        let request = owed(&w, &mut wallet, true).await;
        let mut record = request_record(&w, &wallet, &request).await;
        let allowance = "0b4f9c1e-8d2a-4e6b-9f3c-5a7d1e2b8c40";
        record.allowance_id = Some(paykit_lib::AllowanceId::parse(allowance).unwrap());
        let natural = natural_key::request_record(&request.payee, &request.request_hash);
        write_payer_record(&mut wallet, &natural, &record).await;
        if paid {
            phone.receive(None).await.unwrap();
            pay(&mut phone, &request, true).await.unwrap();
        }
        homeserver_silent(&w);
        let (from, before) = (w.router.log().len(), spent(&w));
        let refused = by_policy(&mut wallet, &request, january()).await;
        let refused = refused.unwrap_err();
        let told = if paid {
            Refusal::AlreadyPaid
        } else {
            Refusal::ManualOnly
        };
        assert_eq!(refused.refusal(), Some(&told));
        assert_eq!(asked(&w, from, "/records/"), 1, "paid {paid}");
        // No claim, no wait for the Homeserver.
        assert_eq!(spent(&w), before, "paid {paid}");
    }
}

#[tokio::test]
async fn test_own_identity_not_read_for_an_automatic_payment_held_after_a_restore() {
    // The hold lasts until alice confirms it, so each automatic try reads the period's record
    // alone: that decides first, as her phone may have paid the period since.
    for paid in [false, true] {
        let w = World::new();
        let mut phone = w.wallet("phone").await;
        let (mut wallet, request) = held_after_restore(&w).await;
        if paid {
            phone.receive(None).await.unwrap();
            pay(&mut phone, &request, true).await.unwrap();
        }
        homeserver_silent(&w);
        let (from, before) = (w.router.log().len(), spent(&w));
        let refused = by_policy(&mut wallet, &request, january()).await;
        let refused = refused.unwrap_err();
        let told = match refused.refusal() {
            Some(Refusal::AlreadyPaid) => paid,
            Some(Refusal::HeldAfterRestore { .. }) => !paid,
            _ => false,
        };
        assert!(told, "paid {paid}: {refused:?}");
        assert_eq!(asked(&w, from, "/records/"), 1, "paid {paid}");
        // No claim, no wait for the Homeserver.
        assert_eq!(spent(&w), before, "paid {paid}");
    }
}

/// What alice's Homeserver answers for her `identity.json` once bob's was read.
enum Then {
    /// The copy her wallet holds.
    Same,
    /// Nothing: it can't be reached.
    Down,
    /// One that removes her wallet.
    Removed(Box<IdentityDoc>),
}

/// A Homeserver on which bob's `identity.json` takes a minute, and alice's reads as `then` says
/// from then on.
struct SlowPayee {
    inner: Arc<TestHomeserver>,
    clock: Arc<pubky_dispatch_client::clock::TestClock>,
    alice: [u8; 32],
    bob: [u8; 32],
    then: Then,
    down: std::sync::atomic::AtomicBool,
}

impl HomeserverReader for SlowPayee {
    fn get(
        &self,
        identity: [u8; 32],
        path: String,
        limit_ms: Option<u64>,
    ) -> BoxFuture<'_, Result<Option<Vec<u8>>, TransportError>> {
        use std::sync::atomic::Ordering::SeqCst;
        if identity == self.bob && path == IDENTITY_PATH {
            self.clock.advance_ms(REVALIDATION_MS);
            match &self.then {
                Then::Same => {}
                Then::Down => self.down.store(true, SeqCst),
                Then::Removed(removal) => self.inner.publish(removal).unwrap(),
            }
        }
        if identity == self.alice && self.down.load(SeqCst) {
            return Box::pin(async { Err(TransportError::Connect("down".into())) });
        }
        self.inner.get(identity, path, limit_ms)
    }
}

#[tokio::test]
async fn test_own_identity_past_60s_while_planning_read_again_before_the_attempt() {
    // The copy confirmed beside the claim is a minute old once the payee's was read: it is
    // confirmed again before the attempt, or none is opened (Paykit spec 4).
    for then in ["same", "down", "removed"] {
        let w = World::new();
        let store = crate::common::store();
        let mut wallet = w.wallet_on("wallet", Arc::clone(&store)).await;
        let request = owed(&w, &mut wallet, false).await;
        let app_id = wallet.app_id();
        let removal = removal_of(&w, &wallet);
        drop(wallet);
        let mut env = w.env(&w.alice, store);
        env.homeserver = Arc::new(SlowPayee {
            inner: Arc::clone(&w.homeserver),
            clock: Arc::clone(&w.clock),
            alice: w.alice_id(),
            bob: w.bob_id(),
            then: match then {
                "same" => Then::Same,
                "down" => Then::Down,
                _ => Then::Removed(Box::new(removal)),
            },
            down: false.into(),
        });
        let mut wallet = Paykit::load(
            env,
            paykit_sdk::PaykitConfig::default(),
            app_id,
            Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
            w.timer(),
        )
        .await
        .unwrap();
        // The wallet's copy of bob's identity.json is past its 10 minutes.
        w.clock.advance_ms(11 * 60_000);
        w.rail.next(Behaviour::Succeed);
        let reads = w.homeserver.identity_reads(&w.alice_id());
        let outcome = pay(&mut wallet, &request, false).await;
        let reads = w.homeserver.identity_reads(&w.alice_id()) - reads;
        if then == "same" {
            let paid = outcome.unwrap();
            assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
            assert_eq!(reads, 2);
            continue;
        }
        let refused = outcome.unwrap_err();
        if then == "down" {
            assert!(
                matches!(refused.refusal(), Some(Refusal::IdentityUnavailable(_))),
                "{refused:?}"
            );
            assert_eq!(reads, 1);
            let status = wallet.request(&request).await.unwrap().status;
            assert_eq!(status, RequestStatus::Open);
        } else {
            assert_eq!(refused.refusal(), Some(&Refusal::AppRemoved), "{refused:?}");
            assert_eq!(reads, 2);
        }
        assert!(wallet.payments().await.unwrap().is_empty(), "{then}");
        assert!(w.rail.all_pay_calls().is_empty(), "{then}");
    }
}
