//! Paying a used Private Payment List again after the payment method's own failure, or when no
//! payment started (Paykit spec 8.4, "After a definite failure"): only by the app that made
//! the attempt, only while the method still says no money moved, and with no request for a
//! newer list.

use std::sync::Arc;

use paykit_lib::bodies::RequestDestination;
use paykit_lib::AttemptId;
use paykit_sdk::rail::{Behaviour, EndpointSelection, FakeRail, RailOutcome, RailPaid};
use paykit_sdk::{
    AppScopes, CommitOutcome, ExecutorDecision, ExecutorPayOptions, ListWaitReason, PayOptions,
    PayOutcome, Paykit, PaykitConfig, PaykitError, Rail, Refusal, RequestRef, Resolution,
    ShownDestination, UnrequestedPayment,
};
use pubky_dispatch_client::app::UserConfirmed;
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::testing::Fault;

use crate::common::{
    btc, draft, endpoint, list_version, request_from, single_use_payload, store, World,
};
use crate::destinations::list_requests_sent;
use crate::finish_reconcile::finish_after_refusals;
use crate::local_state::{held, held_json};
use crate::period_payments::{by_policy, by_user, january, monthly, subscribed_to};
use crate::request_destination::{naming, LIGHTNING, ONCHAIN};
use crate::single_use_lists::{reserved, single_use};

type Paid = paykit_sdk::Result<PayOutcome>;

/// Alice's wallet and bob's shop, whose list 1.1 the wallet holds: a single-use on-chain
/// endpoint, the only one the method pays, beside a reusable one.
async fn listed(w: &World) -> (Paykit, Paykit) {
    w.rail.set_endpoint_identifiers(vec![endpoint(ONCHAIN)]);
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 1))
        .await;
    wallet.receive(None).await.unwrap();
    (wallet, shop)
}

fn to_bob(w: &World, options: PayOptions) -> UnrequestedPayment {
    UnrequestedPayment::new(w.bob_id(), btc("1")).with_options(options)
}

/// `app` pays bob without a request.
async fn pays(w: &World, app: &mut Paykit) -> Paid {
    app.pay_without_request(to_bob(w, PayOptions::default()))
        .await
        .outcome
}

/// `wallet` pays the one-time `request` with `options`, by hand or automatically.
async fn by(
    wallet: &mut Paykit,
    request: &RequestRef,
    options: PayOptions,
    automatic: bool,
) -> Paid {
    if automatic {
        wallet.pay_request_automatically(request, options).await
    } else {
        wallet.pay_request(request, options).await
    }
    .outcome
}

/// The attempt `outcome` says the method reported failed.
fn failed(outcome: Paid) -> AttemptId {
    match outcome.unwrap() {
        PayOutcome::Failed {
            attempt_id, reason, ..
        } => {
            assert_eq!(reason, "the payment method reported a failure");
            attempt_id
        }
        other => panic!("a failed payment: {other:?}"),
    }
}

/// The attempt `outcome` paid, to the single-use endpoint of the list `counter` names.
fn paid(w: &World, outcome: Paid, counter: u64) -> AttemptId {
    let outcome = outcome.unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    let attempt = outcome.attempt_id();
    assert_eq!(
        w.rail.paid_payload(&attempt),
        Some(single_use_payload(list_version(1, counter)))
    );
    attempt
}

/// The payment waits for a newer list, and hands nothing to the method.
fn waits(refused: &PaykitError) -> bool {
    matches!(refused.refusal(), Some(Refusal::WaitingForList { .. }))
}

/// The attempts the record of the shop's list marks as having used it, all of list 1.1's
/// single-use endpoint.
async fn used_by(w: &World, app: &Paykit, shop: &Paykit) -> Vec<String> {
    use paykit_lib::collections::Collection;
    let target = pubky_dispatch_client::app::RecordTarget::new(
        pubky_dispatch_client::app::Collection::new(
            Collection::PaymentLists.name(),
            Collection::PaymentLists.policy(None),
        ),
        &paykit_lib::derive::natural_key::payment_list(&w.bob_id(), &shop.app_id()),
    );
    let key = app.app().record_key(&target).unwrap();
    let held = app.app().shared_record(&key).await.unwrap().unwrap();
    let value: serde_json::Value = serde_json::from_slice(held.content.value().unwrap()).unwrap();
    let used = value["used"].as_array().cloned().unwrap_or_default();
    used.iter()
        .map(|used| {
            assert_eq!(used["version"], serde_json::json!(list_version(1, 1)));
            assert_eq!(used["endpoint"], ONCHAIN);
            used["attempt_id"].as_str().unwrap().to_owned()
        })
        .collect()
}

/// The one destination a preview shows: list 1.1's single-use endpoint, with nothing for the
/// user to confirm.
fn shown_again(shown: paykit_sdk::Result<Vec<ShownDestination>>) -> PayOptions {
    let shown = shown.unwrap();
    assert_eq!(shown.len(), 1, "{shown:?}");
    assert_eq!(
        shown[0].payload.as_str(),
        single_use_payload(list_version(1, 1))
    );
    assert!(shown[0].confirmations.is_empty(), "{shown:?}");
    naming(&shown[0])
}

/// Both attempts are marked, and bob was asked for no newer list.
async fn both_marked_and_nothing_asked(
    w: &World,
    wallet: &Paykit,
    shop: &Paykit,
    attempts: [AttemptId; 2],
) {
    assert_ne!(attempts[0], attempts[1]);
    assert_eq!(
        used_by(w, wallet, shop).await,
        attempts.map(|attempt| attempt.to_text())
    );
    assert!(list_requests_sent(w, wallet).await.is_empty());
    assert_eq!(w.rail.all_executions().len(), 1);
}

#[tokio::test]
async fn test_list_after_failure_request_paid_from_the_same_list() {
    for automatic in [false, true] {
        let w = World::new();
        let (mut wallet, mut shop) = listed(&w).await;
        let mut any = draft("1", w.clock.now_ms());
        any.destination = RequestDestination::Any;
        let request = request_from(&mut shop, w.alice_id(), any).await;
        wallet.receive(None).await.unwrap();
        w.rail.next(Behaviour::Fail);
        let first = failed(by(&mut wallet, &request, PayOptions::default(), automatic).await);
        let options = shown_again(
            wallet
                .request_destination_preview(&request, PayOptions::default())
                .await,
        );
        let second = paid(&w, by(&mut wallet, &request, options, automatic).await, 1);
        both_marked_and_nothing_asked(&w, &wallet, &shop, [first, second]).await;

        // The payee credits the payment by its proof.
        shop.receive(None).await.unwrap();
        let sale = shop.payee_activity().await.unwrap()[0].clone();
        assert_eq!(sale.attempt_id, Some(second));
        assert!(shop.verify_payment(&sale.record).await.unwrap().is_some());
    }
}

#[tokio::test]
async fn test_list_after_failure_billing_period_paid_from_the_same_list() {
    for automatic in [false, true] {
        let w = World::new();
        let (mut wallet, mut shop) = listed(&w).await;
        let mut by_list = monthly();
        by_list.destination = RequestDestination::Any;
        let (request, _): (RequestRef, _) =
            subscribed_to(&w, &mut shop, &mut wallet, by_list).await;
        let period = january();
        w.rail.next(Behaviour::Fail);
        let first = failed(if automatic {
            by_policy(&mut wallet, &request, period).await
        } else {
            by_user(&mut wallet, &request, period, PayOptions::default()).await
        });
        let options = shown_again(
            Box::pin(wallet.period_destination_preview(&request, &period, PayOptions::default()))
                .await,
        );
        let again = if automatic {
            by_policy(&mut wallet, &request, period).await
        } else {
            by_user(&mut wallet, &request, period, options).await
        };
        let second = paid(&w, again, 1);
        both_marked_and_nothing_asked(&w, &wallet, &shop, [first, second]).await;
    }
}

#[tokio::test]
async fn test_list_after_failure_payment_without_a_request_paid_from_the_same_list() {
    let w = World::new();
    let (mut wallet, shop) = listed(&w).await;
    w.rail.next(Behaviour::Fail);
    let first = failed(pays(&w, &mut wallet).await);
    let options = shown_again(
        wallet
            .contact_destination_preview(&to_bob(&w, PayOptions::default()))
            .await,
    );
    let again = wallet.pay_without_request(to_bob(&w, options)).await;
    let second = paid(&w, again.outcome, 1);
    both_marked_and_nothing_asked(&w, &wallet, &shop, [first, second]).await;

    // The payment made used the list up: the next one waits for a newer list.
    let used = pays(&w, &mut wallet).await.unwrap_err();
    assert!(waits(&used), "{used:?}");
    assert_eq!(list_requests_sent(&w, &wallet).await.len(), 1);
}

/// How an attempt ends with no payment started for it.
#[derive(Clone, Copy, Debug)]
enum NotStarted {
    /// The method refused its first call.
    Refused,
    /// Its batch went only once the call had returned, and the resume ended it.
    NeverCalled,
    /// The host ended its wait before the handoff.
    EndedInItsWait,
}

/// The attempt of a payment without a request that ends as `how`.
async fn not_started(w: &World, wallet: &mut Paykit, how: NotStarted) -> AttemptId {
    let outcome = match how {
        NotStarted::Refused => {
            w.rail.next(Behaviour::Refuse);
            pays(w, wallet).await.unwrap()
        }
        NotStarted::NeverCalled => {
            w.alice.dispatch().fail_next(Fault::Unreachable {
                path: "/ops".into(),
                after: 0,
            });
            let kept = pays(w, wallet).await.unwrap_err();
            assert!(kept.kept_batch().is_some(), "{kept:?}");
            wallet.resume_payments().await.unwrap().remove(0)
        }
        NotStarted::EndedInItsWait => {
            let waiting = wallet
                .pay_without_request_staged(to_bob(w, PayOptions::default()), |_staged| async {
                    CommitOutcome::Pending
                })
                .await
                .outcome
                .unwrap();
            wallet
                .fail_staged_attempt(waiting.attempt_id(), "not funded".into())
                .await
                .unwrap()
        }
    };
    assert!(
        matches!(outcome, PayOutcome::Failed { .. }),
        "{how:?}: {outcome:?}"
    );
    outcome.attempt_id()
}

#[tokio::test]
async fn test_list_after_failure_no_payment_started_paid_from_the_same_list() {
    for how in [
        NotStarted::Refused,
        NotStarted::NeverCalled,
        NotStarted::EndedInItsWait,
    ] {
        let w = World::new();
        let (mut wallet, shop) = listed(&w).await;
        let first = not_started(&w, &mut wallet, how).await;
        let options = shown_again(
            wallet
                .contact_destination_preview(&to_bob(&w, PayOptions::default()))
                .await,
        );
        let again = wallet.pay_without_request(to_bob(&w, options)).await;
        let second = paid(&w, again.outcome, 1);
        both_marked_and_nothing_asked(&w, &wallet, &shop, [first, second]).await;
        if matches!(how, NotStarted::EndedInItsWait) {
            // The method was never given it, so it isn't asked about it.
            assert_eq!(w.rail.lookups_asked(&first), 0);
        }
    }
}

#[tokio::test]
async fn test_list_after_failure_call_without_an_answer_keeps_the_list_used() {
    // The method may have been given the payment, and here it was: nothing says that no
    // payment started, so the list stays used up.
    let w = World::new();
    let (mut wallet, _shop) = listed(&w).await;
    w.rail.next(Behaviour::LoseAnswer);
    let first = pays(&w, &mut wallet).await.unwrap();
    assert!(matches!(first, PayOutcome::Pending { .. }), "{first:?}");
    let refused = wallet
        .contact_destination_preview(&to_bob(&w, PayOptions::default()))
        .await
        .unwrap_err();
    assert!(waits(&refused), "{refused:?}");
    let refused = pays(&w, &mut wallet).await.unwrap_err();
    assert!(waits(&refused), "{refused:?}");
    assert_eq!(list_requests_sent(&w, &wallet).await.len(), 1);

    let ended = wallet.resume_payments().await.unwrap().remove(0);
    assert_eq!(paid(&w, Ok(ended), 1), first.attempt_id());
    let refused = pays(&w, &mut wallet).await.unwrap_err();
    assert!(waits(&refused), "{refused:?}");
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

#[tokio::test]
async fn test_list_after_failure_reusable_endpoint_of_the_same_list_paid() {
    // The failure used up the whole version, so the version's other endpoints are payable
    // again with it.
    let w = World::new();
    let (mut wallet, _shop) = listed(&w).await;
    w.rail.next(Behaviour::Fail);
    failed(pays(&w, &mut wallet).await);
    w.rail.set_endpoint_identifiers(vec![endpoint(LIGHTNING)]);
    let outcome = pays(&w, &mut wallet).await.unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    assert!(list_requests_sent(&w, &wallet).await.is_empty());
}

#[tokio::test]
async fn test_list_after_failure_open_attempt_keeps_the_list_used() {
    let w = World::new();
    let (mut wallet, _shop) = listed(&w).await;
    w.rail.next(Behaviour::Hang);
    let first = pays(&w, &mut wallet).await.unwrap();
    assert!(matches!(first, PayOutcome::Pending { .. }), "{first:?}");
    let refused = pays(&w, &mut wallet).await.unwrap_err();
    assert!(waits(&refused), "{refused:?}");
    // The method's failure isn't in the journal yet: the attempt is still open.
    w.rail.settle(&first.attempt_id(), false);
    let refused = pays(&w, &mut wallet).await.unwrap_err();
    assert!(waits(&refused), "{refused:?}");
    assert_eq!(w.rail.all_pay_calls().len(), 1);

    let ended = wallet.resume_payments().await.unwrap().remove(0);
    assert_eq!(failed(Ok(ended)), first.attempt_id());
    paid(&w, pays(&w, &mut wallet).await, 1);
}

#[tokio::test]
async fn test_list_after_failure_uncertain_again_keeps_the_list_used() {
    // The method said the payment failed, and then shows it running, or can't be asked.
    type Uncertain = fn(&World, &AttemptId);
    let cases: [Uncertain; 2] = [
        |w, attempt| w.rail.report_lookup_pending(attempt),
        |w, attempt| w.rail.set_lookup_unavailable(attempt, true),
    ];
    for uncertain in cases {
        let w = World::new();
        let (mut wallet, mut shop) = listed(&w).await;
        w.rail.next(Behaviour::Fail);
        let first = failed(pays(&w, &mut wallet).await);
        uncertain(&w, &first);
        let refused = pays(&w, &mut wallet).await.unwrap_err();
        assert!(waits(&refused), "{refused:?}");
        assert_eq!(w.rail.all_pay_calls().len(), 1);
        assert_eq!(list_requests_sent(&w, &wallet).await.len(), 1);

        // A newer list is paid whatever became of the attempt on the one before.
        w.clock.advance_ms(1_000);
        w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 2))
            .await;
        wallet.receive(None).await.unwrap();
        paid(&w, pays(&w, &mut wallet).await, 2);
    }
}

#[tokio::test]
async fn test_list_after_failure_by_the_users_word_keeps_the_list_used() {
    let w = World::new();
    let (mut wallet, _shop) = listed(&w).await;
    w.rail.next(Behaviour::Hang);
    let first = pays(&w, &mut wallet).await.unwrap().attempt_id();
    // The method lists nothing of the attempt: only the user says it failed.
    w.rail.forget_history(&first);
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    wallet
        .resolve_attempt(&obligation, first, Resolution::Failed, UserConfirmed::new())
        .await
        .unwrap();
    let refused = wallet
        .contact_destination_preview(&to_bob(&w, PayOptions::default()))
        .await
        .unwrap_err();
    assert!(waits(&refused), "{refused:?}");
    let refused = pays(&w, &mut wallet).await.unwrap_err();
    assert!(waits(&refused), "{refused:?}");
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

#[tokio::test]
async fn test_list_after_failure_another_own_app_keeps_the_list_used() {
    let w = World::new();
    w.rail.set_endpoint_identifiers(vec![endpoint(ONCHAIN)]);
    let mut wallet = w.wallet("wallet").await;
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    let apps = [wallet.app_id(), phone.app_id()];
    w.list_to_alice(&mut shop, &apps, list_version(1, 1)).await;
    phone.receive(None).await.unwrap();
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Fail);
    failed(pays(&w, &mut wallet).await);

    // The phone can't tell what became of the wallet's attempt.
    phone.receive(None).await.unwrap();
    let refused = pays(&w, &mut phone).await.unwrap_err();
    assert!(waits(&refused), "{refused:?}");
    assert_eq!(w.rail.all_pay_calls().len(), 1);
    // The wallet can, and the phone's attempts would count against it in the same way.
    paid(&w, pays(&w, &mut wallet).await, 1);
}

#[tokio::test]
async fn test_list_after_failure_restored_wallet_keeps_the_list_used() {
    // Restored from a backup that holds the failed attempt, and from one that lacks it.
    for holds_attempt in [true, false] {
        let w = World::new();
        let (mut wallet, _shop) = listed(&w).await;
        let before = wallet.backup().await.unwrap();
        w.rail.next(Behaviour::Fail);
        failed(pays(&w, &mut wallet).await);
        let backup = if holds_attempt {
            wallet.backup().await.unwrap()
        } else {
            before
        };
        drop(wallet);
        let mut restored = Paykit::restore(
            w.env(&w.alice, store()),
            PaykitConfig::default(),
            &backup,
            Arc::clone(&w.rail) as Arc<dyn Rail>,
            w.timer(),
        )
        .await
        .unwrap();
        finish_after_refusals(&w, &mut restored).await;
        let refused = pays(&w, &mut restored).await.unwrap_err();
        assert!(waits(&refused), "{holds_attempt}: {refused:?}");
        assert_eq!(w.rail.all_pay_calls().len(), 1);
    }
}

#[tokio::test]
async fn test_list_after_failure_found_paid_after_all_keeps_the_list_used() {
    // The method corrects its failure before the next payment, which has an obligation of its
    // own: the payment made is found by asking about the attempt that used the list.
    let w = World::new();
    let (mut wallet, _shop) = listed(&w).await;
    w.rail.next(Behaviour::Fail);
    let first = failed(pays(&w, &mut wallet).await);
    w.rail.complete_after_failure(&first);
    let refused = pays(&w, &mut wallet).await.unwrap_err();
    assert!(waits(&refused), "{refused:?}");

    // It is reported paid with its proof, once, and the list stays used.
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(),
            [PayOutcome::Paid { attempt_id, proof_msg_id: Some(_), .. }] if *attempt_id == first),
        "{resumed:?}"
    );
    let refused = wallet
        .contact_destination_preview(&to_bob(&w, PayOptions::default()))
        .await
        .unwrap_err();
    assert!(waits(&refused), "{refused:?}");
    let refused = pays(&w, &mut wallet).await.unwrap_err();
    assert!(waits(&refused), "{refused:?}");
    assert_eq!(w.rail.all_pay_calls().len(), 1);
    assert_eq!(w.rail.all_executions().len(), 1);
}

#[tokio::test]
async fn test_list_after_failure_endpoint_no_longer_taken_asks_for_a_newer_list() {
    // The invoice failed for good, as once it has expired or was paid otherwise: the method
    // leaves it out of its choice. The list is used up again, the payee learns that it has to
    // set a newer one, and that one is paid.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    shop.publish_list_to(w.alice_id(), reserved("lno1first"))
        .await
        .unwrap();
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Fail);
    failed(pays(&w, &mut wallet).await);
    let shown = wallet
        .contact_destination_preview(&to_bob(&w, PayOptions::default()))
        .await
        .unwrap()
        .remove(0);
    assert_eq!(shown.payload.as_str(), "lno1first");
    assert!(list_requests_sent(&w, &wallet).await.is_empty());

    w.rail.set_selection(|candidates, _| {
        let taken = candidates
            .iter()
            .filter(|candidate| candidate.payload.as_str() != "lno1first");
        Ok(EndpointSelection::new(
            taken.map(|candidate| candidate.id).collect(),
        ))
    });
    // The payment of what was shown, the next preview and the next payment all wait for the
    // newer list, which is asked for once.
    let refused = wallet
        .pay_without_request(to_bob(&w, naming(&shown)))
        .await
        .outcome
        .unwrap_err();
    assert!(waits(&refused), "{refused:?}");
    let refused = wallet
        .contact_destination_preview(&to_bob(&w, PayOptions::default()))
        .await
        .unwrap_err();
    assert!(waits(&refused), "{refused:?}");
    let refused = pays(&w, &mut wallet).await.unwrap_err();
    assert!(waits(&refused), "{refused:?}");
    assert_eq!(
        list_requests_sent(&w, &wallet).await,
        [(Some(shop.app_id()), Some(list_version(1, 1)))]
    );

    shop.receive(None).await.unwrap();
    let waiting = shop.lists_waiting_for_endpoints().await.unwrap();
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].recipient, w.alice_id());
    assert_eq!(waiting[0].reason, ListWaitReason::Used);
    shop.publish_list_to(w.alice_id(), reserved("lno1second"))
        .await
        .unwrap();
    wallet.receive(None).await.unwrap();
    let outcome = pays(&w, &mut wallet).await.unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    assert_eq!(
        w.rail.paid_payload(&outcome.attempt_id()).as_deref(),
        Some("lno1second")
    );
}

#[tokio::test]
async fn test_list_after_failure_a_newer_list_is_paid_instead() {
    let w = World::new();
    let (mut wallet, mut shop) = listed(&w).await;
    w.rail.next(Behaviour::Fail);
    failed(pays(&w, &mut wallet).await);
    w.clock.advance_ms(1_000);
    w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 2))
        .await;
    wallet.receive(None).await.unwrap();
    paid(&w, pays(&w, &mut wallet).await, 2);
}

/// A list of bob's second app, which alice's `wallet` receives beside the shop's: one
/// single-use endpoint the method pays, `bc1qtill`.
async fn second_list(w: &World, wallet: &mut Paykit) -> Paykit {
    let scopes = AppScopes::new().request().build().unwrap();
    let mut till = w.join(&w.bob, "till", scopes).await;
    till.app_mut().invite(&w.alice_id()).await.unwrap();
    let endpoints = [(endpoint(ONCHAIN), single_use("bc1qtill"))];
    till.publish_list_to(w.alice_id(), endpoints.into_iter().collect())
        .await
        .unwrap();
    wallet.receive(None).await.unwrap();
    till
}

/// The method corrects its failure of `attempt` while it is asked for the `nth` time from now
/// on: the answers before it still say failed, that one and those after it paid.
fn complete_at_lookup(rail: &Arc<FakeRail>, attempt: AttemptId, nth: usize) {
    let next = Arc::clone(rail);
    rail.during_next_lookup(move || match nth {
        0 | 1 => next.complete_after_failure(&attempt),
        _ => complete_at_lookup(&next, attempt, nth - 1),
    });
}

/// The payment is refused as paid, nothing more went to the method, bob was asked for no
/// list, and the resume reports `first` paid with its proof.
async fn paid_by_the_first(w: &World, wallet: &mut Paykit, refused: Paid, first: AttemptId) {
    let refused = refused.unwrap_err();
    assert_eq!(
        refused.refusal(),
        Some(&Refusal::AlreadyPaid),
        "{refused:?}"
    );
    assert_eq!(w.rail.all_pay_calls().len(), 1);
    assert_eq!(w.rail.all_executions().len(), 1);
    assert!(list_requests_sent(w, wallet).await.is_empty());
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(),
            [PayOutcome::Paid { attempt_id, proof_msg_id: Some(_), .. }] if *attempt_id == first),
        "{resumed:?}"
    );
}

/// What alice's wallet pays, and who starts it.
#[derive(Clone, Copy, Debug)]
struct Asked {
    period: bool,
    automatic: bool,
}

impl Asked {
    /// The request, to any list of bob's, that `wallet` received, and accepted for a
    /// subscription.
    async fn request(self, w: &World, shop: &mut Paykit, wallet: &mut Paykit) -> RequestRef {
        if self.period {
            let mut by_list = monthly();
            by_list.destination = RequestDestination::Any;
            return subscribed_to(w, shop, wallet, by_list).await.0;
        }
        let mut any = draft("1", w.clock.now_ms());
        any.destination = RequestDestination::Any;
        let request = request_from(shop, w.alice_id(), any).await;
        wallet.receive(None).await.unwrap();
        request
    }

    async fn pay(self, wallet: &mut Paykit, request: &RequestRef, options: PayOptions) -> Paid {
        match (self.period, self.automatic) {
            (true, true) => by_policy(wallet, request, january()).await,
            (true, false) => by_user(wallet, request, january(), options).await,
            (false, automatic) => by(wallet, request, options, automatic).await,
        }
    }
}

/// The method corrects its failure between the check of the obligation's earlier attempts and
/// the choice of a list: what `asked` is paid, whether or not another app of bob's has a list
/// to pay (`two_lists`).
async fn found_paid_while_choosing(asked: Asked, two_lists: bool) {
    let w = World::new();
    let (mut wallet, mut shop) = listed(&w).await;
    if two_lists {
        second_list(&w, &mut wallet).await;
    }
    let request = asked.request(&w, &mut shop, &mut wallet).await;
    w.rail.next(Behaviour::Fail);
    let first = failed(
        asked
            .pay(&mut wallet, &request, PayOptions::default())
            .await,
    );
    complete_at_lookup(&w.rail, first, 2);
    let refused = asked
        .pay(&mut wallet, &request, PayOptions::default())
        .await;
    paid_by_the_first(&w, &mut wallet, refused, first).await;
}

#[tokio::test]
async fn test_list_after_failure_request_found_paid_takes_no_other_list() {
    for automatic in [false, true] {
        let period = false;
        found_paid_while_choosing(Asked { period, automatic }, true).await;
    }
}

#[tokio::test]
async fn test_list_after_failure_billing_period_found_paid_takes_no_other_list() {
    for automatic in [false, true] {
        let period = true;
        found_paid_while_choosing(Asked { period, automatic }, true).await;
    }
}

#[tokio::test]
async fn test_list_after_failure_found_paid_asks_for_no_newer_list() {
    for period in [false, true] {
        let automatic = false;
        found_paid_while_choosing(Asked { period, automatic }, false).await;
    }
}

#[tokio::test]
async fn test_list_after_failure_own_obligation_found_paid_when_read_again() {
    // The method no longer takes the endpoint shown, so the lists are read again for what is
    // offered now, and it corrects its failure only then: paid, not a changed destination.
    for period in [false, true] {
        let asked = Asked {
            period,
            automatic: false,
        };
        let w = World::new();
        let (mut wallet, mut shop) = listed(&w).await;
        let request = asked.request(&w, &mut shop, &mut wallet).await;
        w.rail.next(Behaviour::Fail);
        let first = failed(
            asked
                .pay(&mut wallet, &request, PayOptions::default())
                .await,
        );
        let options = shown_again(if period {
            Box::pin(wallet.period_destination_preview(&request, &january(), PayOptions::default()))
                .await
        } else {
            wallet
                .request_destination_preview(&request, PayOptions::default())
                .await
        });
        second_list(&w, &mut wallet).await;
        w.rail.set_selection(|candidates, _| {
            let taken = candidates
                .iter()
                .filter(|candidate| candidate.payload.as_str() == "bc1qtill");
            Ok(EndpointSelection::new(
                taken.map(|candidate| candidate.id).collect(),
            ))
        });
        complete_at_lookup(&w.rail, first, 3);
        let refused = asked.pay(&mut wallet, &request, options).await;
        paid_by_the_first(&w, &mut wallet, refused, first).await;
    }
}

#[tokio::test]
async fn test_list_after_failure_own_obligation_found_paid_after_the_executor_allowed_it() {
    // Under an Allowance the lists are read before the host's own check and again after it,
    // and the method corrects its failure in between.
    let (w, mut wallet, mut shop, key) = Box::pin(crate::allowance_executor::first_grant()).await;
    w.rail.set_history_payer(wallet.identity());
    w.rail.set_endpoint_identifiers(vec![endpoint(ONCHAIN)]);
    w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 1))
        .await;
    wallet.receive(None).await.unwrap();
    second_list(&w, &mut wallet).await;
    let asked = Asked {
        period: false,
        automatic: true,
    };
    let request = asked.request(&w, &mut shop, &mut wallet).await;
    w.rail.next(Behaviour::Fail);
    let first = failed(
        Box::pin(wallet.pay_under_allowance(&request, &key))
            .await
            .outcome,
    );
    let rail = Arc::clone(&w.rail);
    let refused = Box::pin(
        wallet.pay_under_allowance_with(&request, &key, |_| async move {
            rail.complete_after_failure(&first);
            ExecutorDecision::Allow(ExecutorPayOptions::default())
        }),
    )
    .await
    .outcome;
    paid_by_the_first(&w, &mut wallet, refused, first).await;
}

#[tokio::test]
async fn test_list_after_failure_other_obligation_found_paid_pays_another_list() {
    // The payment found made is another one: this one is still to pay, from the list the
    // first didn't use.
    let w = World::new();
    let (mut wallet, _shop) = listed(&w).await;
    second_list(&w, &mut wallet).await;
    w.rail.next(Behaviour::Fail);
    let first = failed(pays(&w, &mut wallet).await);
    complete_at_lookup(&w.rail, first, 1);
    let second = pays(&w, &mut wallet).await.unwrap();
    assert!(matches!(second, PayOutcome::Paid { .. }), "{second:?}");
    assert_ne!(
        w.rail.paid_payload(&first),
        w.rail.paid_payload(&second.attempt_id())
    );
    assert_eq!(w.rail.all_executions().len(), 2);
}

/// The user marks an orphaned attempt of the wallet's paid from the phone before the wallet
/// wrote its failure on the claim: a failure the method reported or, with `refused`, a call
/// it refused. The claim says the attempt was paid, so the list stays used up.
async fn done_from_the_phone(refused: bool) {
    let w = World::new();
    let (mut wallet, _shop) = listed(&w).await;
    if refused {
        w.rail.next(Behaviour::Refuse);
        // The attempt goes on its claim, and the failure doesn't.
        w.alice.dispatch().fail_next(Fault::Unreachable {
            path: "/ops".into(),
            after: 1,
        });
    } else {
        w.rail.next(Behaviour::Hang);
    }
    let _ = pays(&w, &mut wallet).await;
    let payment = wallet.payments().await.unwrap().remove(0);
    assert_ne!(payment.stage, paykit_sdk::Stage::Finished);

    // Past the attempt's orphan window another own app may resolve it (Dispatch wire 6.8).
    w.clock.advance_ms(4_201 * 1_000);
    let mut phone = w.wallet("phone").await;
    phone
        .resolve_attempt(
            &payment.obligation,
            payment.attempt_id,
            Resolution::Done,
            UserConfirmed::new(),
        )
        .await
        .unwrap();
    w.rail.settle(&payment.attempt_id, false);
    wallet.resume_payments().await.unwrap();
    let ended = wallet.payments().await.unwrap().remove(0);
    assert_eq!(ended.stage, paykit_sdk::Stage::Finished);

    let unpaid = wallet
        .contact_destination_preview(&to_bob(&w, PayOptions::default()))
        .await
        .unwrap_err();
    assert!(waits(&unpaid), "{unpaid:?}");
    let unpaid = pays(&w, &mut wallet).await.unwrap_err();
    assert!(waits(&unpaid), "{unpaid:?}");
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

#[tokio::test]
async fn test_list_after_failure_done_on_the_claim_of_a_failure_keeps_the_list_used() {
    done_from_the_phone(false).await;
}

#[tokio::test]
async fn test_list_after_failure_done_on_the_claim_of_a_refused_call_keeps_the_list_used() {
    done_from_the_phone(true).await;
}

#[tokio::test]
async fn test_list_after_failure_running_and_then_failed_shown_again() {
    // The method showed the payment running before it failed, as a payment that takes a while
    // does. That it was seen running stays kept, and the preview still shows the list.
    let w = World::new();
    let (mut wallet, shop) = listed(&w).await;
    w.rail.next(Behaviour::Hang);
    let first = pays(&w, &mut wallet).await.unwrap().attempt_id();
    let running = wallet.resume_payments().await.unwrap().remove(0);
    assert!(matches!(running, PayOutcome::Pending { .. }), "{running:?}");
    w.rail.settle(&first, false);
    let ended = wallet.resume_payments().await.unwrap().remove(0);
    assert_eq!(failed(Ok(ended)), first);
    let facts = held_json(&wallet, &format!("jf/{}", first.to_text())).await;
    assert!(!facts["d"]["running_seen"].is_null(), "{facts}");

    let options = shown_again(
        wallet
            .contact_destination_preview(&to_bob(&w, PayOptions::default()))
            .await,
    );
    let again = wallet.pay_without_request(to_bob(&w, options)).await;
    let second = paid(&w, again.outcome, 1);
    assert_eq!(
        used_by(&w, &wallet, &shop).await,
        [first.to_text(), second.to_text()]
    );
    assert!(list_requests_sent(&w, &wallet).await.is_empty());
}

#[tokio::test]
async fn test_list_after_failure_late_answer_paid_names_the_obligation_paid() {
    // A method that keeps no history isn't asked about its failure any more, and then its own
    // late answer says paid. The claim shows the attempt failed, so its obligation is named
    // paid with the proof, as for any payment found made after its failure.
    let w = World::new();
    let (mut wallet, _shop) = listed(&w).await;
    let mut declaration = Rail::declaration(&*w.rail);
    declaration.history = false;
    w.rail.set_declaration(declaration);
    w.rail.next(Behaviour::Fail);
    let first = failed(pays(&w, &mut wallet).await);
    wallet.resume_payments().await.unwrap();
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    let named = format!("ps/{}", pubky_dispatch_core::enc::b64(&obligation));
    assert!(held(&wallet, &named).await.is_none());

    let mut proof = serde_json::Map::new();
    proof.insert("tx".into(), "late".into());
    w.rail
        .keep_handoff_answer(&first, RailOutcome::Paid(RailPaid::new(proof)));
    let refused = pays(&w, &mut wallet).await.unwrap_err();
    assert!(waits(&refused), "{refused:?}");
    assert!(held(&wallet, &named).await.is_some());
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}
