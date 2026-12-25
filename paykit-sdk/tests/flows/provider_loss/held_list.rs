//! Paying from a Private Payment List from before a provider loss: whichever own app brought
//! its record to the new service, only its reusable endpoints are paid, by hand, and its
//! publisher is asked for a newer list (Paykit spec 6, A list from before a provider loss).
//! The record's current write was taken from a recovery upload, which a version alone doesn't
//! name (Paykit spec 8.4; Dispatch wire 6.2, 6.3). A list whose record the service no longer
//! holds is never paid from, after a loss or without one (Paykit spec 6).

use std::collections::BTreeMap;
use std::sync::Arc;

use paykit_lib::allowances::AllowanceTerms;
use paykit_lib::bodies::{ListEndpoint, PrivatePaymentList, RequestDestination};
use paykit_lib::PaymentEndpointPayload;
use paykit_sdk::rail::Behaviour;
use paykit_sdk::{
    AppScopes, PayOptions, PayOutcome, Paykit, PaykitError, RailDeclaration, Refusal, RequestRef,
    UnrequestedPayment,
};
use pubky_dispatch_client::app::{OpBatch, UserConfirmed};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::testing::ScriptedDispatch;
use pubky_dispatch_core::ops::Condition;
use pubky_dispatch_core::records::{RemovedApp, CLOCK_TOLERANCE_MS};

use super::{declare_loss, doubt_of, executions, follow_generation, follow_loss, held_after_loss};
use crate::common::{btc, draft, endpoint, list_version, request_from, World, HOUR_MS};
use crate::destinations::list_requests_sent;
use crate::request_destination::{lightning_list, list_until, two_apps};
use crate::unrequested::{list_record, stored_list, used_entries};

const SINGLE_USE: &str = "btc-bitcoin-p2wpkh";
const REUSABLE: &str = "btc-lightning-bolt12";

/// Bob's request that any of his destinations may be paid for.
async fn asked(w: &World, shop: &mut Paykit, value: &str) -> RequestRef {
    let mut any = draft(value, w.clock.now_ms());
    any.destination = RequestDestination::Any;
    request_from(shop, w.alice_id(), any).await
}

/// Bob's request, received well past the loss's window, which ends at `uncertain_until_ms`, and
/// past the block floor written again after the loss: it may be paid automatically.
async fn asked_after(
    w: &World,
    shop: &mut Paykit,
    wallet: &mut Paykit,
    uncertain_until_ms: u64,
) -> RequestRef {
    let after = uncertain_until_ms + CLOCK_TOLERANCE_MS + HOUR_MS;
    w.clock.advance_ms(after.saturating_sub(w.clock.now_ms()));
    let request = asked(w, shop, "1").await;
    wallet.receive(None).await.unwrap();
    request
}

fn at(id: &str) -> PayOptions {
    PayOptions::default().with_endpoint(endpoint(id))
}

/// `app` pays bob without a request, at the list's endpoint `id`.
async fn pays(w: &World, app: &mut Paykit, id: &str) -> paykit_sdk::Result<PayOutcome> {
    app.pay_without_request(UnrequestedPayment::new(w.bob_id(), btc("1")).with_options(at(id)))
        .await
        .outcome
}

/// Whether the current write of the list's record, as `app` holds it, needs naming.
async fn from_an_upload(w: &World, app: &Paykit) -> bool {
    let key = app.app().record_key(&list_record(app, w).await.0).unwrap();
    matches!(
        app.app().record_condition(&key).await.unwrap(),
        Condition::RecordCurrent { .. }
    )
}

/// `app` pays the one-time `request` at the list's endpoint `id`, by hand or automatically.
async fn pays_request(
    app: &mut Paykit,
    request: &RequestRef,
    id: &str,
    automatic: bool,
) -> paykit_sdk::Result<PayOutcome> {
    if automatic {
        app.pay_request_automatically(request, at(id)).await
    } else {
        app.pay_request(request, at(id)).await
    }
    .outcome
}

/// The two endpoints of bob's list, each by hand and automatically.
const WAYS: [(&str, bool); 4] = [
    (SINGLE_USE, false),
    (SINGLE_USE, true),
    (REUSABLE, false),
    (REUSABLE, true),
];

/// Every try to pay `request` from the list, whose record `service` holds nothing for, waits for
/// a newer list, or, unless the list is `old`, ends in a conflict until the app read that the
/// record is gone. The method is never called, and the record isn't created again.
async fn never_paid_from(
    w: &World,
    app: &mut Paykit,
    service: &ScriptedDispatch,
    request: &RequestRef,
    (id, automatic): (&str, bool),
    old: bool,
) {
    let key = app.app().record_key(&list_record(app, w).await.0).unwrap();
    for tried in 1..=3 {
        let refused = pays_request(app, request, id, automatic).await;
        let expected = waits_for_list(&refused) || !old && conflicts(&refused);
        assert!(expected, "{id} {automatic} {tried}: {refused:?}");
        assert!(service.record(&key).is_none(), "{id} {automatic} {tried}");
    }
    assert!(w.rail.all_pay_calls().is_empty());
    assert_eq!(executions(w), 0);
}

fn conflicts(paid: &paykit_sdk::Result<PayOutcome>) -> bool {
    matches!(paid, Err(PaykitError::Conflict(_)))
}

fn waits_for_list(paid: &paykit_sdk::Result<PayOutcome>) -> bool {
    matches!(
        paid.as_ref().err().and_then(PaykitError::refusal),
        Some(Refusal::WaitingForList { .. })
    )
}

/// The one way a list from before a loss is paid: at a reusable endpoint, by hand.
fn paid_from_an_old_list((id, automatic): (&str, bool)) -> bool {
    id == REUSABLE && !automatic
}

#[tokio::test]
async fn test_list_missing_the_chosen_endpoint_beside_an_expired_list_asks_again() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let (mut shop, mut seller) = two_apps(&w).await;
    seller.app_mut().invite(&w.alice_id()).await.unwrap();
    let version = list_version(1, 1);
    lightning_list(&w, &mut shop, &[wallet.app_id()], version, "lno1shop").await;
    let invoice = "btc-lightning-bolt11";
    list_until(
        &w,
        "seller-wallet",
        wallet.app_id(),
        invoice,
        "lnbc1seller",
        w.clock.now_ms() + HOUR_MS,
    );
    wallet.receive(None).await.unwrap();
    w.clock.advance_ms(HOUR_MS);

    let outcome = pays(&w, &mut wallet, invoice).await;
    assert!(waits_for_list(&outcome), "{outcome:?}");
    assert!(list_requests_sent(&w, &wallet)
        .await
        .contains(&(Some(seller.app_id()), Some(version))));
    assert!(w.rail.all_pay_calls().is_empty());
}

#[tokio::test]
async fn test_provider_loss_without_a_known_window_allows_only_reusable_endpoints_by_hand() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 1))
        .await;
    let request = asked(&w, &mut shop, "1").await;
    wallet.receive(None).await.unwrap();
    // The loss is recorded without a window covering it (Paykit spec 6).
    let recorded = crate::local_state::versioned(&wallet, serde_json::json!(2)).await;
    crate::local_state::put(&mut wallet, "rl", &recorded).await;

    for id in [SINGLE_USE, REUSABLE] {
        let automatic = pays_request(&mut wallet, &request, id, true).await;
        assert!(held_after_loss(&automatic), "{id}: {automatic:?}");
    }
    let single = pays(&w, &mut wallet, SINGLE_USE).await;
    assert!(waits_for_list(&single), "{single:?}");
    assert!(w.rail.all_pay_calls().is_empty());
    let reusable = pays(&w, &mut wallet, REUSABLE).await;
    assert!(paid(&reusable), "{reusable:?}");
    assert_eq!(executions(&w), 1);
}

#[tokio::test]
async fn test_provider_loss_confirmed_held_list_pays_only_reusable_endpoints_by_hand() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 1))
        .await;
    crate::common::refuse_writes(&w.alice, 2);
    wallet.receive(None).await.unwrap();
    w.clock.advance_ms(60_000);
    declare_loss(&w);
    let until = follow_loss(&mut wallet).await;
    let held = wallet.held_lists().await.unwrap();
    wallet
        .confirm_held_list(&held[0], UserConfirmed::new())
        .await
        .unwrap();
    let request = asked_after(&w, &mut shop, &mut wallet, until).await;
    for id in [SINGLE_USE, REUSABLE] {
        let automatic = pays_request(&mut wallet, &request, id, true).await;
        assert!(waits_for_list(&automatic), "{id}: {automatic:?}");
    }
    let single = pays_request(&mut wallet, &request, SINGLE_USE, false).await;
    assert!(waits_for_list(&single), "{single:?}");
    assert!(w.rail.all_pay_calls().is_empty());
    let reusable = pays_request(&mut wallet, &request, REUSABLE, false).await;
    assert!(paid(&reusable), "{reusable:?}");
    assert_eq!(executions(&w), 1);
}

#[tokio::test]
async fn test_provider_loss_list_held_before_pays_a_request_by_hand() {
    for id in [SINGLE_USE, REUSABLE] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 1))
            .await;
        let request = asked(&w, &mut shop, "1").await;
        wallet.receive(None).await.unwrap();
        w.clock.advance_ms(60_000);
        declare_loss(&w);
        follow_loss(&mut wallet).await;
        assert!(from_an_upload(&w, &wallet).await);

        // The request may have been paid before the loss: only the user's confirmation of
        // that doubt lets it be paid (Paykit spec 7.3).
        let automatic = wallet.pay_request_automatically(&request, at(id)).await;
        assert!(held_after_loss(&automatic.outcome), "{automatic:?}");
        let doubt = doubt_of(&wallet.pay_request(&request, at(id)).await.outcome);
        assert_eq!(executions(&w), 0);
        let confirmed = at(id).with_may_be_paid_confirmed(doubt);
        let outcome = wallet.pay_request(&request, confirmed).await.outcome;
        if id == REUSABLE {
            assert!(paid(&outcome), "{outcome:?}");
        } else {
            assert!(waits_for_list(&outcome), "{outcome:?}");
        }
        assert_eq!(executions(&w), u64::from(id == REUSABLE));
        assert!(used_entries(&wallet, &w).await.is_empty(), "{id}");
    }
}

#[tokio::test]
async fn test_provider_loss_list_held_before_pays_a_later_request_by_hand_only() {
    // The wallet brought its own list to the new service. Its date decides, not who brought
    // it, and the shop is asked for a newer one when nothing of it may be paid.
    for way in WAYS {
        let (id, automatic) = way;
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 1))
            .await;
        wallet.receive(None).await.unwrap();
        w.clock.advance_ms(60_000);
        declare_loss(&w);
        let uncertain_until_ms = follow_loss(&mut wallet).await;
        let request = asked_after(&w, &mut shop, &mut wallet, uncertain_until_ms).await;
        assert!(from_an_upload(&w, &wallet).await);
        let outcome = pays_request(&mut wallet, &request, id, automatic).await;
        let asks = list_requests_sent(&w, &wallet).await.len();
        if paid_from_an_old_list(way) {
            assert!(paid(&outcome), "{way:?}: {outcome:?}");
            assert_eq!((executions(&w), asks), (1, 0), "{way:?}");
        } else {
            assert!(waits_for_list(&outcome), "{way:?}: {outcome:?}");
            assert_eq!((executions(&w), asks), (0, 1), "{way:?}");
        }
    }
}

#[tokio::test]
async fn test_provider_loss_list_absent_at_the_new_service_is_not_paid() {
    // The new service holds nothing for the list's record: a list of that payee may have been
    // used up or withdrawn (Paykit spec 6, "Missing history"). No try pays over it or creates it
    // again.
    for way in WAYS {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 1))
            .await;
        wallet.receive(None).await.unwrap();
        w.clock.advance_ms(60_000);
        let next = declare_loss(&w);
        let target = list_record(&wallet, &w).await.0;
        let key = wallet.app().record_key(&target).unwrap();
        wallet.app_mut().refresh_identity().await.unwrap();
        wallet.app_mut().follow_provider().await.unwrap();
        next.drop_record(&key).unwrap();
        let uncertain_until_ms = follow_loss(&mut wallet).await;
        let request = asked_after(&w, &mut shop, &mut wallet, uncertain_until_ms).await;
        let old = !paid_from_an_old_list(way);
        never_paid_from(&w, &mut wallet, &next, &request, way, old).await;
    }
}

#[tokio::test]
async fn test_list_whose_record_disappeared_is_not_paid() {
    // With no provider loss, the service stops holding the live record of the list (Paykit
    // spec 6, "A record that disappears"): the app keeps its copy, and pays nothing from it.
    for way in WAYS {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 1))
            .await;
        let request = asked(&w, &mut shop, "1").await;
        wallet.receive(None).await.unwrap();
        let target = list_record(&wallet, &w).await.0;
        let key = wallet.app().record_key(&target).unwrap();
        w.alice.dispatch().drop_record(&key).unwrap();
        never_paid_from(&w, &mut wallet, w.alice.dispatch(), &request, way, false).await;
    }
}

#[tokio::test]
async fn test_provider_loss_list_replaced_by_another_own_app_since_conflicts_and_is_read_again() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    let apps = [wallet.app_id(), phone.app_id()];
    w.list_to_alice(&mut shop, &apps, list_version(1, 1)).await;
    wallet.receive(None).await.unwrap();
    phone.receive(None).await.unwrap();
    w.clock.advance_ms(60_000);
    let service = declare_loss(&w);
    follow_loss(&mut wallet).await;
    follow_loss(&mut phone).await;
    assert!(from_an_upload(&w, &wallet).await);

    // The phone's write of the next list replaces the one the wallet still holds.
    next_list(&w, &service, &mut phone).await;
    let raced = pays(&w, &mut wallet, REUSABLE).await;
    assert!(conflicts(&raced), "{raced:?}");
    assert_eq!(executions(&w), 0);
    // The next try builds on the phone's write, and pays from the list it holds.
    let again = pays(&w, &mut wallet, REUSABLE).await;
    assert!(paid(&again), "{again:?}");
    assert!(!from_an_upload(&w, &wallet).await);
    assert_eq!(executions(&w), 1);
}

#[tokio::test]
async fn test_provider_loss_list_under_a_refused_write_from_an_upload_is_not_paid() {
    // The phone's write marks the list's version used, and holds another list at that
    // version: the wallet refuses it and keeps the list it read. After the loss that write is
    // the current one, taken from an upload. The wallet can name it, but it isn't the write
    // the list was read from (Paykit spec 8.4, wire 5.4; Dispatch spec 8.2).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    let version = list_version(1, 1);
    w.list_to_alice(&mut shop, &[wallet.app_id(), phone.app_id()], version)
        .await;
    wallet.receive(None).await.unwrap();
    phone.receive(None).await.unwrap();
    let (target, mut value) = list_record(&phone, &w).await;
    value["list"] = stored_list(&w, version, "bc1qother");
    value["used"] = serde_json::json!([{
        "version": version,
        "endpoint": SINGLE_USE,
        "attempt_id": paykit_lib::AttemptId::generate().unwrap().to_text(),
    }]);
    let value = serde_json::to_vec(&value).unwrap();
    let write = phone
        .app_mut()
        .record_op(&target, Some(&value), Vec::new())
        .await
        .unwrap();
    phone
        .app_mut()
        .submit_batch(OpBatch::for_protocol("paykit").entry(write))
        .await
        .unwrap();
    wallet.receive(None).await.unwrap();
    w.clock.advance_ms(60_000);
    declare_loss(&w);
    follow_loss(&mut phone).await;
    follow_loss(&mut wallet).await;
    let key = wallet.app().record_key(&target).unwrap();
    let held = wallet.app().shared_record(&key).await.unwrap().unwrap();
    assert!(held.flagged, "{held:?}");
    assert!(from_an_upload(&w, &wallet).await);
    assert!(used_entries(&wallet, &w).await.is_empty());

    let refused = pays(&w, &mut wallet, REUSABLE).await;
    assert!(conflicts(&refused), "{refused:?}");
    assert_eq!(executions(&w), 0);
}

/// Alice's signer removes `app` at `service`, the new one.
fn remove(w: &World, service: &ScriptedDispatch, app: [u8; 16]) {
    let now = w.clock.now_ms();
    service.revoke(app).unwrap();
    let doc = w
        .alice
        .sign_next(|body| {
            body.apps.retain(|listed| listed.app_id != app);
            body.removed.push(RemovedApp {
                app_id: app,
                distrust_from: now,
            });
        })
        .unwrap();
    service.deliver_identity(&doc).unwrap();
}

/// Bob's list as only the phone received it before a provider loss, brought to the new
/// service by the phone: nothing there dates that write.
struct FromThePhone {
    wallet: Paykit,
    /// The new service.
    service: Arc<ScriptedDispatch>,
    /// Bob's request, received past the loss's window ([`asked_after`]).
    request: RequestRef,
    /// The Allowance at bob the wallet executes, accepted after the loss, for one endpoint.
    allowance: [u8; 32],
}

/// The list from the phone at the new service, and an Allowance for its endpoint `id`. With
/// `removed`, alice's signer removed the phone before the wallet read the record: the wallet
/// holds it as doubtful (Dispatch spec 10.3 check 2, 12.2 step 3).
async fn list_from_the_phone(w: &World, id: &str, removed: bool) -> FromThePhone {
    let scopes = AppScopes::new().allowance_execute().build().unwrap();
    let mut wallet = w.join(&w.alice, "wallet", scopes).await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    let mut phone = w.wallet("phone").await;
    let scopes = AppScopes::new().allowance().request().build().unwrap();
    let mut shop = w.join(&w.bob, "shop", scopes).await;
    w.list_to_alice(&mut shop, &[phone.app_id()], list_version(1, 1))
        .await;
    phone.receive(None).await.unwrap();
    w.clock.advance_ms(60_000);
    let service = declare_loss(w);
    follow_loss(&mut phone).await;
    if removed {
        remove(w, &service, phone.app_id());
    }
    let uncertain_until_ms = follow_loss(&mut wallet).await;
    let request = asked_after(w, &mut shop, &mut wallet, uncertain_until_ms).await;

    let terms = AllowanceTerms::from_json(&serde_json::json!({
        "asset": "btc", "lifetime_amount_limit": "100", "period_limits": [],
        "per_payment_amount": null, "active_from": null, "expires_at": null,
        "allowed_payment_endpoint_identifiers": [id]
    }))
    .unwrap();
    let proposed = wallet
        .propose_executable_allowance(w.bob_id(), terms, UserConfirmed::new())
        .await
        .unwrap();
    shop.receive(None).await.unwrap();
    let offer = shop.allowances().await.unwrap().entries.pop().unwrap();
    shop.accept_allowance(&offer.record).await.unwrap();
    wallet.receive(None).await.unwrap();
    wallet
        .resume_allowance_executor(&proposed.record)
        .await
        .unwrap();
    assert_eq!(doubtful(w, &wallet).await, removed);
    FromThePhone {
        wallet,
        service,
        request,
        allowance: proposed.record,
    }
}

impl FromThePhone {
    /// The wallet pays the request under the Allowance.
    async fn pays_automatically(&mut self) -> paykit_sdk::Result<PayOutcome> {
        self.wallet
            .pay_under_allowance(&self.request, &self.allowance)
            .await
            .outcome
    }
}

/// Bob's shop sends `app` its next list at `service`, which replaces the phone's write.
async fn next_list(w: &World, service: &ScriptedDispatch, app: &mut Paykit) {
    let offered = |payload: &str, single_use| ListEndpoint {
        payload: PaymentEndpointPayload::new(payload).unwrap(),
        single_use,
    };
    let body = PrivatePaymentList {
        version: list_version(1, 2),
        payment_endpoints: BTreeMap::from([
            (endpoint(SINGLE_USE), offered("bc1qnext", true)),
            (endpoint(REUSABLE), offered("lno1next", false)),
        ]),
        expires_at: w.clock.now_ms() + 24 * HOUR_MS,
    }
    .to_body()
    .unwrap();
    let kind = "paykit.private_payment_list";
    let list = w.sign_as(&w.bob, "shop", &w.alice, kind, Vec::new(), body);
    let keys = w.bob.identity().app_keys("shop");
    let cert = w.bob.dispatch().app(&keys.app_id_bytes()).cert.unwrap();
    service
        .send_plaintext(w.bob_id(), &cert, &list, &[app.app_id()])
        .unwrap();
    app.receive(None).await.unwrap();
    assert!(!doubtful(w, app).await);
}

/// Whether `app` holds the list's record as doubtful; nothing else pauses it.
async fn doubtful(w: &World, app: &Paykit) -> bool {
    let key = app.app().record_key(&list_record(app, w).await.0).unwrap();
    let held = app.app().shared_record(&key).await.unwrap().unwrap();
    assert!(
        !held.divergent && !held.flagged && !held.not_taken,
        "{held:?}"
    );
    held.doubtful
}

fn paid(outcome: &paykit_sdk::Result<PayOutcome>) -> bool {
    matches!(outcome, Ok(PayOutcome::Paid { .. }))
}

#[tokio::test]
async fn test_provider_loss_list_from_another_own_app_is_paid_by_hand_only() {
    // Whether the phone that brought the list to the new service is still listed or was
    // removed changes nothing: the list's date decides.
    for removed in [false, true] {
        for id in [SINGLE_USE, REUSABLE] {
            let w = World::new();
            let mut s = Box::pin(list_from_the_phone(&w, id, removed)).await;
            for _ in 0..2 {
                let refused = Box::pin(s.pays_automatically()).await;
                assert!(waits_for_list(&refused), "{removed} {id}: {refused:?}");
            }
            assert!(w.rail.all_pay_calls().is_empty());
            assert!(s.wallet.payments().await.unwrap().is_empty());
            assert_eq!(list_requests_sent(&w, &s.wallet).await.len(), 1);

            // The user pays the same request by hand, at a reusable endpoint of the same list.
            let by_hand = pays_request(&mut s.wallet, &s.request, id, false).await;
            if id == REUSABLE {
                assert!(paid(&by_hand), "{removed}: {by_hand:?}");
            } else {
                assert!(waits_for_list(&by_hand), "{removed}: {by_hand:?}");
            }
            assert_eq!(executions(&w), u64::from(id == REUSABLE));
        }
    }
}

#[tokio::test]
async fn test_provider_loss_new_list_over_an_old_one_is_paid_automatically() {
    for removed in [false, true] {
        for id in [SINGLE_USE, REUSABLE] {
            let w = World::new();
            let mut s = Box::pin(list_from_the_phone(&w, id, removed)).await;
            let refused = Box::pin(s.pays_automatically()).await;
            assert!(waits_for_list(&refused), "{removed} {id}: {refused:?}");
            next_list(&w, &s.service, &mut s.wallet).await;
            let automatic = Box::pin(s.pays_automatically()).await;
            assert!(paid(&automatic), "{removed} {id}: {automatic:?}");
            assert_eq!(executions(&w), 1);
        }
    }
}

#[tokio::test]
async fn test_provider_loss_single_use_endpoint_paid_before_by_a_lost_app_is_not_paid_again() {
    // The phone pays at the list's single-use endpoint. The service and the phone are lost
    // before the wallet reads the phone's mark, and the wallet brings its older copy, with
    // no mark, to the new service: nothing there shows that the endpoint was paid.
    for automatic in [true, false] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut phone = w.wallet("phone").await;
        let mut shop = w.shop().await;
        let apps = [wallet.app_id(), phone.app_id()];
        w.list_to_alice(&mut shop, &apps, list_version(1, 1)).await;
        wallet.receive(None).await.unwrap();
        phone.receive(None).await.unwrap();
        let by_phone = pays(&w, &mut phone, SINGLE_USE).await;
        assert!(paid(&by_phone), "{by_phone:?}");
        drop(phone);
        w.clock.advance_ms(60_000);
        let service = declare_loss(&w);
        let uncertain_until_ms = follow_loss(&mut wallet).await;
        assert!(used_entries(&wallet, &w).await.is_empty());

        let request = asked_after(&w, &mut shop, &mut wallet, uncertain_until_ms).await;
        let again = pays_request(&mut wallet, &request, SINGLE_USE, automatic).await;
        assert!(waits_for_list(&again), "{automatic}: {again:?}");
        assert_eq!(executions(&w), 1, "{automatic}");

        next_list(&w, &service, &mut wallet).await;
        let next = pays_request(&mut wallet, &request, SINGLE_USE, automatic).await;
        assert!(paid(&next), "{automatic}: {next:?}");
        assert_eq!(executions(&w), 2, "{automatic}");
    }
}

#[tokio::test]
async fn test_provider_loss_handoff_by_hand_repeated_once_its_list_is_from_a_removed_app() {
    // The user's payment is made from the list the wallet brought to the new service. Then
    // the phone brings a later write of that record, and is removed before the wallet reads
    // it: the handoff is repeated, as the user started it.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    let apps = [wallet.app_id(), phone.app_id()];
    w.list_to_alice(&mut shop, &apps, list_version(1, 1)).await;
    wallet.receive(None).await.unwrap();
    phone.receive(None).await.unwrap();
    let by_phone = pays(&w, &mut phone, SINGLE_USE).await;
    assert!(paid(&by_phone), "{by_phone:?}");
    w.clock.advance_ms(60_000);
    let service = declare_loss(&w);
    let uncertain_until_ms = follow_loss(&mut wallet).await;
    let request = asked_after(&w, &mut shop, &mut wallet, uncertain_until_ms).await;
    w.rail.next(Behaviour::Hang);
    let begun = pays_request(&mut wallet, &request, REUSABLE, false).await;
    let Ok(PayOutcome::Pending { attempt_id, .. }) = begun else {
        panic!("{begun:?}");
    };
    // A method that repeats a handoff and can't say what became of it.
    w.rail.set_declaration(
        RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_idempotent(true),
    );
    assert!(!doubtful(&w, &wallet).await);
    follow_generation(&mut phone).await;
    remove(&w, &service, phone.app_id());
    wallet.app_mut().refresh_identity().await.unwrap();
    let target = list_record(&wallet, &w).await.0;
    wallet.app_mut().read_record_fresh(&target).await.unwrap();
    assert!(doubtful(&w, &wallet).await);

    wallet.resume_payments().await.unwrap();
    assert_eq!(w.rail.pay_calls(&attempt_id), 2);
}
