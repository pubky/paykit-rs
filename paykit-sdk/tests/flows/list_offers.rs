//! A shop credits a proof that names its own Private Payment List only for what that version
//! offered the payer (Paykit spec 8.4, "Only what it offered").

use paykit_lib::bodies::{ListEndpoint, PaymentProof, PRIVATE_LIST_MAX_AGE_MS};
use paykit_lib::{AttemptId, PaymentEndpointPayload};
use paykit_sdk::{
    AppScopes, ListVersion, PayOptions, PayOutcome, PayeeStatus, Paykit, PaykitConfig, ProofWait,
    RequestDestination, UnrequestedPayment,
};

use crate::common::{
    btc, draft, endpoint, list_version, offer_key, request_from, store, World, HOUR_MS,
};
use crate::publishing::Endpoints;
use pubky_dispatch_client::clock::Clock;

const LIGHTNING: &str = "btc-lightning-bolt12";
const ONCHAIN: &str = "btc-bitcoin-p2wpkh";

/// A list with one endpoint, on Lightning.
fn lightning(payload: &str, single_use: bool) -> Endpoints {
    let offered = ListEndpoint {
        payload: PaymentEndpointPayload::new(payload).unwrap(),
        single_use,
    };
    [(endpoint(LIGHTNING), offered)].into_iter().collect()
}

/// A proof from alice's wallet, which names `version` of the list of bob's app `app`.
struct Claim {
    app: [u8; 16],
    version: ListVersion,
    on: &'static str,
    /// The payload her payment moved money to.
    paid: &'static str,
    tx: &'static str,
    /// The request paid, if any.
    request: Option<[u8; 32]>,
}

impl Claim {
    fn new(shop: &Paykit, counter: u64, on: &'static str, paid: &'static str) -> Self {
        Self {
            app: shop.app_id(),
            version: list_version(1, counter),
            on,
            paid,
            tx: "t1",
            request: None,
        }
    }

    /// Send it to `targets`, bob's apps, as a payment the method confirms.
    fn send(&self, w: &World, targets: &[[u8; 16]]) -> AttemptId {
        let proof = PaymentProof {
            attempt_id: AttemptId::generate().unwrap(),
            billing_period: None,
            payment_endpoint_identifier: endpoint(self.on),
            payment_app_id: self.app,
            list_version: Some(self.version),
            amount: self.request.is_none().then(|| btc("1")),
            allowance_id: None,
            label: None,
            payment_reference: None,
            proof: serde_json::json!({ "rail": "fake", "tx": self.tx })
                .as_object()
                .cloned()
                .unwrap(),
        };
        w.rail.confirm_payment(
            &proof.attempt_id,
            Some(self.paid),
            btc("1"),
            proof.proof.clone(),
        );
        let refs: Vec<_> = self.request.into_iter().collect();
        let body = proof.to_body(refs.len()).unwrap();
        w.inject(
            &w.alice,
            "wallet",
            &w.bob,
            targets,
            "paykit.payment_proof",
            refs,
            body,
        );
        proof.attempt_id
    }
}

/// The payload each check of the proof of `attempt` was handed, in the order of the checks.
fn handed(w: &World, attempt: AttemptId) -> Vec<Option<String>> {
    let checks = w.rail.proof_checks().into_iter();
    checks
        .filter(|check| check.attempt_id == attempt)
        .map(|check| check.payload.map(|p| p.as_str().to_owned()))
        .collect()
}

/// Every check of `attempt` was handed `payload`, and there was one.
fn assert_handed(w: &World, attempt: AttemptId, payload: Option<&str>) {
    let handed = handed(w, attempt);
    assert!(!handed.is_empty());
    assert!(
        handed.iter().all(|one| one.as_deref() == payload),
        "{handed:?}"
    );
}

/// The shop credits its one record whose proof is `attempt`'s.
async fn assert_credited(shop: &mut Paykit, attempt: AttemptId) {
    let record = record_of(shop, attempt).await.expect("the record is open");
    assert!(shop.confirm_payment(&record).await.unwrap().is_some());
}

async fn record_of(shop: &Paykit, attempt: AttemptId) -> Option<[u8; 32]> {
    let activity = shop.payee_activity().await.unwrap();
    activity
        .iter()
        .find(|one| one.attempt_id == Some(attempt))
        .map(|one| one.record)
}

/// The proof of `attempt` waits as one that isn't confirmed: no record, credit or notice.
async fn assert_kept(shop: &mut Paykit) {
    let waiting = shop.waiting_proofs().await.unwrap();
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].wait, ProofWait::NotConfirmed);
    let record = waiting[0].record;
    assert_eq!(shop.confirm_payment(&record).await.unwrap(), None);
    assert_eq!(shop.verify_payment(&record).await.unwrap(), None);
    assert!(shop.payee_activity().await.unwrap().is_empty());
    assert_eq!(shop.waiting_proofs().await.unwrap().len(), 1);
    assert!(shop.notices().await.unwrap().is_empty());
}

async fn holds_offer(shop: &Paykit, to: &[u8; 32], version: ListVersion) -> bool {
    let at = offer_key(to, version);
    let held = shop.app().protocol_get("paykit", at.as_bytes()).await;
    held.unwrap().is_some()
}

async fn restored(
    w: &World,
    backup: &paykit_sdk::PaykitBackup,
    storage: std::sync::Arc<dyn pubky_dispatch_client::store::StateStore>,
) -> Paykit {
    Paykit::restore(
        w.env(&w.bob, storage),
        PaykitConfig::default(),
        backup,
        w.rail.clone(),
        w.timer(),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn test_list_offers_method_is_handed_what_the_named_version_offered() {
    // Two versions offer different payloads under one identifier. The wallet pays the first
    // after the shop signed the second, and the second after the shop withdrew the list.
    for single_use in [false, true] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let alice = w.alice_id();
        shop.app_mut().invite(&alice).await.unwrap();
        let mut paid = Vec::new();
        shop.publish_list_to(alice, lightning("lno1first", single_use))
            .await
            .unwrap();
        for next in [Some("lno1second"), None] {
            wallet.receive(None).await.unwrap();
            match next {
                Some(next) => {
                    shop.publish_list_to(alice, lightning(next, single_use))
                        .await
                }
                None => shop.withdraw_list_from(alice).await,
            }
            .unwrap();
            let payment = UnrequestedPayment::new(w.bob_id(), btc("0.001"))
                .with_options(PayOptions::default().with_endpoint(endpoint(LIGHTNING)));
            let outcome = wallet.pay_without_request(payment).await.outcome.unwrap();
            assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
            paid.push(outcome.attempt_id());
        }
        shop.receive(None).await.unwrap();
        for (attempt, payload) in paid.into_iter().zip(["lno1first", "lno1second"]) {
            assert_credited(&mut shop, attempt).await;
            // Asked again once its receipt is written, too.
            assert_credited(&mut shop, attempt).await;
            let record = record_of(&shop, attempt).await.unwrap();
            let before = handed(&w, attempt).len();
            assert!(shop.verify_payment(&record).await.unwrap().is_some());
            // Once: what the method confirms for the payload offered isn't asked again.
            assert_eq!(handed(&w, attempt).len(), before + 1);
            assert_handed(&w, attempt, Some(payload));
        }
    }
}

#[tokio::test]
async fn test_list_offers_kept_for_a_version_replaced_before_its_delivery() {
    let w = World::new();
    let _wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let alice = w.alice_id();
    shop.app_mut().invite(&alice).await.unwrap();
    // Alice's Dispatch answers nothing, so neither version is seen accepted.
    w.router.remove(w.alice.origin());
    for payload in ["lno1first", "lno1second"] {
        shop.publish_list_to(alice, lightning(payload, false))
            .await
            .unwrap();
    }
    for (counter, payload, tx) in [(1, "lno1first", "t1"), (2, "lno1second", "t2")] {
        let mut claim = Claim::new(&shop, counter, LIGHTNING, payload);
        claim.tx = tx;
        let attempt = claim.send(&w, &[shop.app_id()]);
        shop.receive(None).await.unwrap();
        assert_credited(&mut shop, attempt).await;
        assert_handed(&w, attempt, Some(payload));
    }
}

#[tokio::test]
async fn test_list_offers_payload_not_offered_is_kept_and_not_credited() {
    // An endpoint the version doesn't have, one of a withdrawal, and another payload than
    // the offered one, which the method refuses.
    for (counter, on, paid, asked) in [
        (1, ONCHAIN, "bc1qother", None),
        (2, LIGHTNING, "lno1first", None),
        (1, LIGHTNING, "lno1other", Some("lno1first")),
    ] {
        let w = World::new();
        let _wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let alice = w.alice_id();
        shop.app_mut().invite(&alice).await.unwrap();
        shop.publish_list_to(alice, lightning("lno1first", false))
            .await
            .unwrap();
        shop.withdraw_list_from(alice).await.unwrap();
        assert!(holds_offer(&shop, &alice, list_version(1, 2)).await);
        let claim = Claim::new(&shop, counter, on, paid);
        let attempt = claim.send(&w, &[shop.app_id()]);
        for _ in 0..2 {
            shop.receive(None).await.unwrap();
            assert_kept(&mut shop).await;
        }
        assert_handed(&w, attempt, asked);
    }
}

#[tokio::test]
async fn test_list_offers_proof_not_offered_goes_where_its_sender_did_not_pay() {
    let w = World::new();
    let _wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let alice = w.alice_id();
    shop.app_mut().invite(&alice).await.unwrap();
    shop.publish_list_to(alice, lightning("lno1first", false))
        .await
        .unwrap();
    let claim = Claim::new(&shop, 1, ONCHAIN, "bc1qother");
    let attempt = claim.send(&w, &[shop.app_id()]);
    w.rail.state_payer(&attempt, w.carol_id());
    shop.receive(None).await.unwrap();
    assert!(shop.waiting_proofs().await.unwrap().is_empty());
    assert!(shop.payee_activity().await.unwrap().is_empty());
    assert!(shop.notices().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_list_offers_version_above_the_counter_waits_for_its_offer() {
    let w = World::new();
    let _wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let alice = w.alice_id();
    shop.app_mut().invite(&alice).await.unwrap();
    shop.publish_list_to(alice, lightning("lno1first", false))
        .await
        .unwrap();
    let claim = Claim::new(&shop, 2, LIGHTNING, "lno1second");
    let attempt = claim.send(&w, &[shop.app_id()]);
    shop.receive(None).await.unwrap();
    assert_kept(&mut shop).await;
    assert_handed(&w, attempt, None);

    shop.publish_list_to(alice, lightning("lno1second", false))
        .await
        .unwrap();
    shop.receive(None).await.unwrap();
    assert_credited(&mut shop, attempt).await;
    assert_eq!(
        handed(&w, attempt).last().unwrap().as_deref(),
        Some("lno1second")
    );
}

#[tokio::test]
async fn test_list_offers_requested_proof_credited_only_for_what_was_offered() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let alice = w.alice_id();
    shop.app_mut().invite(&alice).await.unwrap();
    shop.publish_list_to(alice, lightning("lno1first", false))
        .await
        .unwrap();
    for (counter, on, paid, tx, credited) in [
        (1, ONCHAIN, "bc1qother", "t1", false),
        (2, LIGHTNING, "lno1first", "t2", false),
        (1, LIGHTNING, "lno1first", "t3", true),
    ] {
        let mut draft = draft("1", w.clock.now_ms());
        draft.destination = RequestDestination::Any;
        let request = request_from(&mut shop, alice, draft).await;
        wallet.receive(None).await.unwrap();
        let mut claim = Claim::new(&shop, counter, on, paid);
        claim.tx = tx;
        claim.request = Some(request.request_hash);
        let attempt = claim.send(&w, &[shop.app_id()]);
        shop.receive(None).await.unwrap();
        let record = record_of(&shop, attempt).await.unwrap();
        let receipt = shop.confirm_payment(&record).await.unwrap();
        assert_eq!(receipt.is_some(), credited, "{tx}");
        let activity = shop.payee_activity().await.unwrap();
        let shown = activity.iter().find(|one| one.record == record).unwrap();
        if credited {
            assert_eq!(shown.status, PayeeStatus::Receipted);
            assert_handed(&w, attempt, Some("lno1first"));
        } else {
            // The proof stays in its record, and the method isn't asked about it.
            assert_eq!(shown.status, PayeeStatus::ProofReceived);
            assert!(handed(&w, attempt).is_empty());
        }
        assert!(shop.notices().await.unwrap().is_empty());
    }
}

#[tokio::test]
async fn test_list_offers_request_naming_another_payload_is_not_credited() {
    // The request names its own endpoint. A proof of it that names a list version is of
    // both only when they offer the same payload.
    for (listed, credited) in [("lno1requested", true), ("lno1listed", false)] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let alice = w.alice_id();
        shop.app_mut().invite(&alice).await.unwrap();
        shop.publish_list_to(alice, lightning(listed, false))
            .await
            .unwrap();
        let mut draft = draft("1", w.clock.now_ms());
        let requested = PaymentEndpointPayload::new("lno1requested").unwrap();
        draft.destination =
            RequestDestination::Endpoints([(endpoint(LIGHTNING), requested)].into());
        let request = request_from(&mut shop, alice, draft).await;
        wallet.receive(None).await.unwrap();
        let mut claim = Claim::new(&shop, 1, LIGHTNING, "lno1requested");
        claim.request = Some(request.request_hash);
        let attempt = claim.send(&w, &[shop.app_id()]);
        shop.receive(None).await.unwrap();
        let record = record_of(&shop, attempt).await.unwrap();
        let receipt = shop.confirm_payment(&record).await.unwrap();
        assert_eq!(receipt.is_some(), credited, "{listed}");
    }
}

#[tokio::test]
async fn test_list_offers_late_proof_is_judged_by_its_method_alone() {
    let w = World::new();
    let _wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let alice = w.alice_id();
    shop.app_mut().invite(&alice).await.unwrap();
    shop.publish_list_to(alice, lightning("lno1first", true))
        .await
        .unwrap();
    let first = list_version(1, 1);
    // The offer counts until 30 days after the list's expiry.
    w.clock.advance_ms(2 * PRIVATE_LIST_MAX_AGE_MS - HOUR_MS);
    shop.receive(None).await.unwrap();
    assert!(holds_offer(&shop, &alice, first).await);
    let claim = Claim::new(&shop, 1, ONCHAIN, "bc1qother");
    let attempt = claim.send(&w, &[shop.app_id()]);
    shop.receive(None).await.unwrap();
    assert_kept(&mut shop).await;

    w.clock.advance_ms(HOUR_MS);
    shop.receive(None).await.unwrap();
    assert_credited(&mut shop, attempt).await;
    assert_handed(&w, attempt, None);
    // The payloads themselves go within a day.
    w.clock.advance_ms(24 * HOUR_MS);
    shop.receive(None).await.unwrap();
    assert!(!holds_offer(&shop, &alice, first).await);
}

#[tokio::test]
async fn test_list_offers_restore_from_before_the_version_loses_no_payment() {
    // The backup knows of no list to alice, and its installation signed one since.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let alice = w.alice_id();
    shop.app_mut().invite(&alice).await.unwrap();
    let backup = shop.backup().await.unwrap();
    shop.publish_list_to(alice, lightning("lno1first", false))
        .await
        .unwrap();
    wallet.receive(None).await.unwrap();
    drop(shop);
    let payment = UnrequestedPayment::new(w.bob_id(), btc("0.001"));
    let outcome = wallet.pay_without_request(payment).await.outcome.unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    let attempt = outcome.attempt_id();

    let mut shop = restored(&w, &backup, store()).await;
    assert!(!holds_offer(&shop, &alice, list_version(1, 1)).await);
    for _ in 0..2 {
        shop.receive(None).await.unwrap();
    }
    // The shared counter shows the version was reserved. What it offered is lost, so the
    // method alone judges the proof.
    assert_credited(&mut shop, attempt).await;
    assert_eq!(handed(&w, attempt).last().unwrap(), &None);
}

#[tokio::test]
async fn test_list_offers_counter_another_copy_moved_lets_a_kept_proof_open() {
    let w = World::new();
    let _wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let alice = w.alice_id();
    shop.app_mut().invite(&alice).await.unwrap();
    let backup = shop.backup().await.unwrap();
    let mut copy = restored(&w, &backup, store()).await;
    copy.receive(None).await.unwrap();
    let claim = Claim::new(&shop, 1, LIGHTNING, "lno1first");
    let attempt = claim.send(&w, &[shop.app_id()]);
    copy.receive(None).await.unwrap();
    assert_kept(&mut copy).await;

    shop.publish_list_to(alice, lightning("lno1first", false))
        .await
        .unwrap();
    for _ in 0..2 {
        copy.receive(None).await.unwrap();
    }
    assert_credited(&mut copy, attempt).await;
    assert_handed(&w, attempt, None);
}

#[tokio::test]
async fn test_list_offers_restores_keep_what_each_version_offered() {
    // A restore into an empty store brings the backup's offers back. One in place keeps the
    // offer of a version signed after the backup too.
    for in_place in [false, true] {
        let w = World::new();
        let _wallet = w.wallet("wallet").await;
        let storage = store();
        let request = AppScopes::new().request().build().unwrap();
        let mut shop = w
            .join_with(
                &w.bob,
                "shop",
                request,
                PaykitConfig::default(),
                storage.clone(),
            )
            .await;
        let alice = w.alice_id();
        shop.app_mut().invite(&alice).await.unwrap();
        shop.publish_list_to(alice, lightning("lno1first", false))
            .await
            .unwrap();
        let backup = shop.backup().await.unwrap();
        shop.publish_list_to(alice, lightning("lno1second", false))
            .await
            .unwrap();
        drop(shop);
        let target = if in_place { storage } else { store() };
        let mut shop = restored(&w, &backup, target).await;
        assert!(holds_offer(&shop, &alice, list_version(1, 1)).await);
        assert_eq!(
            holds_offer(&shop, &alice, list_version(1, 2)).await,
            in_place
        );
        let mut attempts = Vec::new();
        for (counter, payload, tx) in [(1, "lno1first", "t1"), (2, "lno1second", "t2")] {
            let mut claim = Claim::new(&shop, counter, LIGHTNING, payload);
            claim.tx = tx;
            attempts.push(claim.send(&w, &[shop.app_id()]));
        }
        for _ in 0..2 {
            shop.receive(None).await.unwrap();
        }
        let handed_for = |attempt| handed(&w, attempt).last().unwrap().clone();
        for attempt in &attempts {
            assert_credited(&mut shop, *attempt).await;
        }
        assert_eq!(handed_for(attempts[0]).as_deref(), Some("lno1first"));
        let second = in_place.then_some("lno1second");
        assert_eq!(handed_for(attempts[1]).as_deref(), second);
    }
}

#[tokio::test]
async fn test_list_offers_open_record_credited_by_another_own_app_only() {
    // Bob's till doesn't know what his shop offered: it judges the proof by its method, and
    // opens the record. The shop credits nothing by it, whether the version had no such
    // endpoint or another payload at it, and takes the till's receipt.
    for (on, paid, asked) in [
        (ONCHAIN, "bc1qother", vec![None]),
        (LIGHTNING, "lno1other", vec![Some("lno1first"), None]),
    ] {
        let w = World::new();
        let _wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let mut till = w
            .join(&w.bob, "till", AppScopes::new().request().build().unwrap())
            .await;
        let alice = w.alice_id();
        shop.app_mut().invite(&alice).await.unwrap();
        shop.publish_list_to(alice, lightning("lno1first", false))
            .await
            .unwrap();
        let claim = Claim::new(&shop, 1, on, paid);
        let attempt = claim.send(&w, &[shop.app_id(), till.app_id()]);
        till.receive(None).await.unwrap();
        let record = record_of(&till, attempt).await.expect("the till opens it");
        assert_handed(&w, attempt, None);

        shop.receive(None).await.unwrap();
        assert_eq!(record_of(&shop, attempt).await, Some(record));
        assert_eq!(shop.confirm_payment(&record).await.unwrap(), None);
        assert!(shop.notices().await.unwrap().is_empty());

        till.receive(None).await.unwrap();
        let receipt = till.confirm_payment(&record).await.unwrap();
        assert!(receipt.is_some());
        shop.receive(None).await.unwrap();
        assert_eq!(shop.confirm_payment(&record).await.unwrap(), receipt);
        // The method is asked without the payload offered only where it confirms nothing by it.
        let before = handed(&w, attempt).len();
        assert!(shop.verify_payment(&record).await.unwrap().is_some());
        let handed = handed(&w, attempt).split_off(before);
        let handed: Vec<_> = handed.iter().map(Option::as_deref).collect();
        assert_eq!(handed, asked);
    }
}

#[tokio::test]
async fn test_list_offers_list_of_another_own_app_is_judged_by_the_method() {
    let w = World::new();
    let _wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    shop.publish_list_to(w.alice_id(), lightning("lno1first", true))
        .await
        .unwrap();
    let mut claim = Claim::new(&shop, 1, LIGHTNING, "lno1till");
    claim.app = [9; 16];
    let attempt = claim.send(&w, &[shop.app_id()]);
    shop.receive(None).await.unwrap();
    assert_credited(&mut shop, attempt).await;
    assert_handed(&w, attempt, None);
    // Nor does it use up the shop's own list of that version.
    let waiting = shop.lists_waiting_for_endpoints().await.unwrap();
    assert!(waiting.is_empty(), "{waiting:?}");
}

#[tokio::test]
async fn test_list_offers_version_of_an_earlier_generation_is_judged_by_the_method() {
    // Once bob's identity is at generation 2, his shop reserves no version of generation 1
    // any more, and a loss can have taken the record that would show one it did.
    use crate::common::BOB_ORIGIN;
    use pubky_dispatch_core::records::Inbox;

    let w = World::new();
    let _wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let alice = w.alice_id();
    shop.app_mut().invite(&alice).await.unwrap();
    shop.publish_list_to(alice, lightning("lno1first", false))
        .await
        .unwrap();
    let claim = Claim::new(&shop, 9, LIGHTNING, "lno1ninth");
    let attempt = claim.send(&w, &[shop.app_id()]);
    shop.receive(None).await.unwrap();
    assert_kept(&mut shop).await;

    let service = w.bob.dispatch().change_key_into([74; 32]);
    w.router.add_dispatch(BOB_ORIGIN, &service);
    let current = w
        .bob
        .sign_next(|body| {
            body.generation = 2;
            body.inbox = Inbox::new(BOB_ORIGIN, service.service_key());
        })
        .unwrap();
    service.deliver_identity(&current).unwrap();
    shop.app_mut().refresh_identity().await.unwrap();
    shop.app_mut().follow_provider().await.unwrap();
    shop.receive(None).await.unwrap();
    assert_credited(&mut shop, attempt).await;
    assert_handed(&w, attempt, None);
}
