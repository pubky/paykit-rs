//! Paying from a Private Payment List held since before a provider loss: its record's
//! current write at the new service was taken from a recovery upload, which a version alone
//! doesn't name (Paykit spec 8.4; Dispatch wire 6.2, 6.3). A list whose record the service no
//! longer holds is never paid from, after a loss or without one (Paykit spec 6).

use paykit_lib::bodies::RequestDestination;
use paykit_sdk::{
    PayOptions, PayOutcome, Paykit, PaykitError, Refusal, RequestRef, UnrequestedPayment,
};
use pubky_dispatch_client::app::OpBatch;
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::testing::ScriptedDispatch;
use pubky_dispatch_core::ops::Condition;
use pubky_dispatch_core::records::CLOCK_TOLERANCE_MS;

use super::{declare_loss, doubt_of, executions, follow_loss, held_after_loss};
use crate::common::{btc, draft, endpoint, list_version, request_from, World, HOUR_MS};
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

/// Every try to pay `request` from the list, whose record `service` holds nothing for, ends in
/// a conflict: the method is never called, and the record isn't created again.
async fn never_paid_from(
    w: &World,
    app: &mut Paykit,
    service: &ScriptedDispatch,
    request: &RequestRef,
    (id, automatic): (&str, bool),
) {
    let key = app.app().record_key(&list_record(app, w).await.0).unwrap();
    for tried in 1..=3 {
        let refused = pays_request(app, request, id, automatic).await;
        assert!(conflicts(&refused), "{id} {automatic} {tried}: {refused:?}");
        assert!(service.record(&key).is_none(), "{id} {automatic} {tried}");
    }
    assert!(w.rail.all_pay_calls().is_empty());
    assert_eq!(executions(w), 0);
}

fn conflicts(paid: &paykit_sdk::Result<PayOutcome>) -> bool {
    matches!(paid, Err(PaykitError::Conflict(_)))
}

#[tokio::test]
async fn test_provider_loss_list_held_before_pays_a_request_by_hand() {
    for (id, used) in [(SINGLE_USE, 1), (REUSABLE, 0)] {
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
        let paid = wallet.pay_request(&request, confirmed).await.outcome;
        assert!(
            matches!(paid, Ok(PayOutcome::Paid { .. })),
            "{id}: {paid:?}"
        );
        assert_eq!(executions(&w), 1);
        assert_eq!(used_entries(&wallet, &w).await.len(), used, "{id}");
    }
}

#[tokio::test]
async fn test_provider_loss_list_held_before_pays_a_later_request() {
    for (id, automatic) in WAYS {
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
        let paid = pays_request(&mut wallet, &request, id, automatic).await;
        assert!(
            matches!(paid, Ok(PayOutcome::Paid { .. })),
            "{id} {automatic}: {paid:?}"
        );
        assert_eq!(executions(&w), 1);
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
        never_paid_from(&w, &mut wallet, &next, &request, way).await;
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
        never_paid_from(&w, &mut wallet, w.alice.dispatch(), &request, way).await;
    }
}

#[tokio::test]
async fn test_provider_loss_list_used_by_another_own_app_since_conflicts_and_is_read_again() {
    for id in [SINGLE_USE, REUSABLE] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut phone = w.wallet("phone").await;
        let mut shop = w.shop().await;
        let apps = [wallet.app_id(), phone.app_id()];
        w.list_to_alice(&mut shop, &apps, list_version(1, 1)).await;
        wallet.receive(None).await.unwrap();
        phone.receive(None).await.unwrap();
        w.clock.advance_ms(60_000);
        declare_loss(&w);
        follow_loss(&mut wallet).await;
        follow_loss(&mut phone).await;
        assert!(from_an_upload(&w, &wallet).await);

        // The phone's payment at the single-use endpoint consumes the whole version, which
        // the wallet still holds unused.
        let paid = pays(&w, &mut phone, SINGLE_USE).await;
        assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
        assert!(used_entries(&wallet, &w).await.is_empty());
        let raced = pays(&w, &mut wallet, id).await;
        assert!(conflicts(&raced), "{id}: {raced:?}");
        // The next try builds on the phone's write: the list is used up.
        let again = pays(&w, &mut wallet, id).await;
        assert!(
            matches!(
                again.as_ref().err().and_then(PaykitError::refusal),
                Some(Refusal::WaitingForList { .. })
            ),
            "{id}: {again:?}"
        );
        assert_eq!(executions(&w), 1);
    }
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

    for id in [SINGLE_USE, REUSABLE] {
        let refused = pays(&w, &mut wallet, id).await;
        assert!(conflicts(&refused), "{id}: {refused:?}");
    }
    assert_eq!(executions(&w), 0);
}
