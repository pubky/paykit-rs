//! The own `identity.json` read beside the claim a payment is planned on (Paykit spec 4, 7.2,
//! 14): the claim is judged first, and a copy that can't be confirmed refuses the payment
//! after one wait for the Homeserver, before any attempt.

use std::sync::Arc;

use paykit_sdk::rail::Behaviour;
use paykit_sdk::{
    PayOptions, PayOutcome, Paykit, PaykitError, PeriodPrice, Refusal, RequestRef, RequestStatus,
};
use pubky_dispatch_client::app::{Alarm, AppError, HomeserverReader, REVALIDATION_MS};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::error::TransportError;
use pubky_dispatch_client::testing::TestHomeserver;
use pubky_dispatch_client::transport::BoxFuture;
use pubky_dispatch_core::records::{IdentityDoc, RemovedApp, IDENTITY_PATH};

use crate::common::{draft, endpoint, request_from, World};
use crate::period_payments::{january, monthly, subscribed_to};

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
fn publish_another_body(w: &World, wallet: &Paykit) {
    let mut body = wallet.app().own_identity().body().clone();
    body.data_epoch += 1;
    let other = IdentityDoc::sign(w.alice.identity().key(), body).unwrap();
    w.homeserver.publish(&other).unwrap();
}

#[tokio::test]
async fn test_own_identity_equivocating_stops_the_wallet_after_the_claim_is_judged() {
    for made in [false, true] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut phone = w.wallet("phone").await;
        let request = owed(&w, &mut wallet, false).await;
        if made {
            phone.receive(None).await.unwrap();
            pay(&mut phone, &request, false).await.unwrap();
        }
        let paid = w.rail.all_executions().len();
        publish_another_body(&w, &wallet);
        let refused = pay(&mut wallet, &request, false).await.unwrap_err();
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
