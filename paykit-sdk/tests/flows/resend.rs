//! Re-sends (Paykit spec 9, Paykit wire 4.12): an app that missed a message asks its sender,
//! which re-sends what the request selects, at most once an hour per message.

use paykit_lib::allowances::AllowanceTerms;
use paykit_sdk::{AllowanceRole, AppScopes, MessageDelivery, Paykit, ResendSelection};
use pubky_dispatch_client::app::AppEvent;
use pubky_dispatch_client::clock::Clock;
use serde_json::json;

use crate::common::{draft, World, HOUR_MS};

#[tokio::test]
async fn test_resend_request_answered_once_an_hour() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let sent = shop
        .send_request(w.alice_id(), draft("1", w.clock.now_ms()))
        .await
        .unwrap();
    let request = sent.request.unwrap();
    wallet.receive(None).await.unwrap();

    // The phone joins after the request went out: it was never sealed to it.
    let mut phone = w.wallet("phone").await;
    // Bob's apps read alice's identity.json again once their copy is older than 10 minutes,
    // and then take the phone's messages (Dispatch spec 4.3).
    w.clock.advance_ms(11 * 60_000);
    let ask = ResendSelection::default().with_request_hashes(vec![request.request_hash]);
    phone.request_resend(w.bob_id(), ask.clone()).await.unwrap();
    shop.receive(None).await.unwrap();
    let got = phone.receive(None).await.unwrap();
    assert!(got.applied.contains(&sent.msg_id), "{got:?}");

    // Asked again within the hour, the sender re-sends nothing; after it, it does.
    phone.request_resend(w.bob_id(), ask.clone()).await.unwrap();
    shop.receive(None).await.unwrap();
    let within = phone.receive(None).await.unwrap();
    assert!(within.applied.is_empty(), "{within:?}");
    // The phone already has the message: another copy of it would arrive as a duplicate.
    let events = &within.report.events;
    let copied = |event: &AppEvent| matches!(event, AppEvent::Duplicate { .. });
    assert!(!events.iter().any(copied), "{events:?}");
    w.clock.advance_ms(HOUR_MS + 1);
    phone.request_resend(w.bob_id(), ask).await.unwrap();
    shop.receive(None).await.unwrap();
    let report = phone.receive(None).await.unwrap().report;
    assert!(
        report
            .events
            .iter()
            .any(|e| matches!(e, pubky_dispatch_client::app::AppEvent::Duplicate { .. })),
        "{:?}",
        report.events
    );
}

#[tokio::test]
async fn test_resend_selecting_nothing_refused() {
    let w = World::new();
    let mut phone = w.wallet("phone").await;
    // Bob's apps read alice's identity.json again once their copy is older than 10 minutes,
    // and then take the phone's messages (Dispatch spec 4.3).
    w.clock.advance_ms(11 * 60_000);
    let refused = phone
        .request_resend(w.bob_id(), ResendSelection::default())
        .await
        .unwrap_err();
    assert!(
        matches!(refused, paykit_sdk::PaykitError::Lib(_)),
        "{refused:?}"
    );
}

#[tokio::test]
async fn test_resend_time_selector_matches_a_later_resend_acceptance() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let sent = shop
        .send_request(w.alice_id(), draft("1", w.clock.now_ms()))
        .await
        .unwrap();
    let request = sent.request.unwrap();
    let first_accepted = w.clock.now_ms();
    wallet.receive(None).await.unwrap();

    // The phone joins later and asks for the request by its hash: bob re-sends it, and the
    // re-send is accepted again, an hour and more after the first acceptance.
    w.clock.advance_ms(HOUR_MS + 11 * 60_000);
    let mut phone = w.wallet("phone").await;
    w.clock.advance_ms(11 * 60_000);
    phone
        .request_resend(
            w.bob_id(),
            ResendSelection::default().with_request_hashes(vec![request.request_hash]),
        )
        .await
        .unwrap();
    shop.receive(None).await.unwrap();
    let resent_at = w.clock.now_ms();
    assert!(phone
        .receive(None)
        .await
        .unwrap()
        .applied
        .contains(&sent.msg_id));

    // A tablet joins after that, and asks by time for only the re-send's acceptance: the
    // window misses the first acceptance, and matches the later one (Paykit wire 4.12).
    w.clock.advance_ms(HOUR_MS + 1);
    let mut tablet = w.wallet("tablet").await;
    w.clock.advance_ms(11 * 60_000);
    assert!(first_accepted < resent_at - 1);
    tablet
        .request_resend(
            w.bob_id(),
            ResendSelection::default()
                .with_accepted_from_ms(resent_at - 1)
                .with_accepted_until_ms(resent_at + 1),
        )
        .await
        .unwrap();
    shop.receive(None).await.unwrap();
    let got = tablet.receive(None).await.unwrap();
    assert!(got.applied.contains(&sent.msg_id), "{got:?}");
}

/// The keys under `prefix` in `app`'s own Paykit state.
async fn kept(app: &Paykit, prefix: &[u8]) -> usize {
    app.app()
        .protocol_scan("paykit", prefix)
        .await
        .unwrap()
        .len()
}

/// Whether `app` reads the message `msg_id`, or a copy of one it holds, in one receive.
async fn reads(app: &mut Paykit, msg_id: &str) -> bool {
    let summary = app.receive(None).await.unwrap();
    summary.applied.iter().any(|id| id == msg_id)
        || summary
            .report
            .events
            .iter()
            .any(|e| matches!(e, AppEvent::Duplicate { .. }))
}

/// Sending a `resend_request` takes `paykit_contacts` (Paykit spec 3.1 "Outbound
/// authorization", 3.3): a valid, signed request from an Allowance-only app is dropped at check
/// 8. Its recipient queues no answer, re-sends nothing and spends none of its re-send budget, so
/// the same request from an app of the identity holding `paykit_contacts` is answered at once.
#[tokio::test]
async fn test_resend_request_from_an_app_without_contacts_dropped() {
    let w = World::new();
    let mut shop = w
        .join(
            &w.bob,
            "shop",
            AppScopes::new().request().allowance().build().unwrap(),
        )
        .await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    let mut watcher = w
        .join(
            &w.alice,
            "watcher",
            AppScopes::new().allowance().build().unwrap(),
        )
        .await;
    watcher.app_mut().invite(&w.bob_id()).await.unwrap();
    let terms = AllowanceTerms::from_json(&json!({
        "asset": "btc",
        "per_payment_amount": { "minimum": "0.0001", "maximum": "0.01" },
        "period_limits": [],
        "lifetime_amount_limit": "0.10",
        "active_from": null,
        "expires_at": null,
        "allowed_payment_endpoint_identifiers": null
    }))
    .unwrap();
    let proposal = shop
        .propose_allowance(w.alice_id(), AllowanceRole::Allowee, terms)
        .await
        .unwrap()
        .msg_id;
    assert!(reads(&mut watcher, &proposal).await);

    // The Allowance-only app takes the proposal, so on its word alone bob would re-send it.
    let ask = json!({ "msg_ids": [proposal.clone()] })
        .as_object()
        .cloned()
        .unwrap();
    w.clock.advance_ms(11 * 60_000);
    let dropped = w.inject(
        &w.alice,
        "watcher",
        &w.bob,
        &[shop.app_id()],
        "paykit.resend_request",
        vec![],
        ask.clone(),
    );
    let summary = shop.receive(None).await.unwrap();
    assert!(!summary.applied.contains(&dropped), "{summary:?}");
    assert_eq!(summary.resends, 0);
    assert_eq!(kept(&shop, b"ans/").await, 0);
    assert_eq!(kept(&shop, b"rs/").await, 0);
    assert_eq!(kept(&shop, b"rsd/").await, 0);
    assert!(!reads(&mut watcher, &proposal).await);

    // A phone of alice's holding paykit_contacts joins and asks within the hour: bob re-sends.
    let mut phone = w
        .join(
            &w.alice,
            "phone",
            AppScopes::new().allowance().contacts().build().unwrap(),
        )
        .await;
    w.clock.advance_ms(11 * 60_000);
    let answered = w.inject(
        &w.alice,
        "phone",
        &w.bob,
        &[shop.app_id()],
        "paykit.resend_request",
        vec![],
        ask,
    );
    let summary = shop.receive(None).await.unwrap();
    assert!(summary.applied.contains(&answered), "{summary:?}");
    assert_eq!(kept(&shop, b"rs/").await, 1);
    assert!(reads(&mut phone, &proposal).await);
}

/// Bob's app sells and pays. It sends alice a request and cancels it, and its signer then
/// renews its certificate for `renewed`. Alice's wallet asks for both messages again, and the
/// app answers. Returns how many re-sends the app counted, and how many copies the wallet read.
async fn answered_after_a_renewal(renewed: AppScopes) -> (usize, usize) {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let scopes = AppScopes::new().request().pay().allowance();
    let mut shop = w.join(&w.bob, "shop", scopes.build().unwrap()).await;
    let request = shop
        .send_request(w.alice_id(), draft("1", w.clock.now_ms()))
        .await
        .unwrap();
    let record = shop.payee_activity().await.unwrap()[0].record;
    let cancellation = shop.cancel_sent_request(&record, None).await.unwrap();
    wallet.receive(None).await.unwrap();
    let sent = vec![request.msg_id, cancellation];

    let (app_id, old) = (shop.app_id(), shop.app().cert().clone());
    let scopes = renewed.build().unwrap();
    let renewed = crate::certificate::renew_for(&w, &w.bob, "shop", app_id, &scopes, 1_000);
    crate::certificate::list_for(&w.bob, app_id, &old, &renewed);
    shop.receive(None).await.unwrap();
    assert_eq!(shop.app().cert().hash(), renewed.hash());

    // Alice's wallet reads bob's identity.json again once its copy is older than 10 minutes.
    w.clock.advance_ms(11 * 60_000);
    let ask = ResendSelection::default().with_msg_ids(sent.clone());
    wallet.request_resend(w.bob_id(), ask).await.unwrap();
    let summary = shop.receive(None).await.unwrap();
    assert_eq!(summary.resends, 1, "{summary:?}");
    // Nothing waits in the outbox for a scope the app no longer holds, and each message shows
    // as delivered, as it was.
    let waiting = shop.queued_in_delivery().await.unwrap();
    assert!(waiting.is_empty(), "{waiting:?}");
    for msg_id in &sent {
        let delivery = shop.message_delivery(msg_id).await.unwrap();
        assert!(
            matches!(delivery, Some(MessageDelivery::Accepted { .. })),
            "{delivery:?}"
        );
    }
    let copies = wallet.receive(None).await.unwrap().report.events;
    let copies = copies
        .iter()
        .filter(|event| matches!(event, AppEvent::Duplicate { .. }))
        .count();
    (kept(&shop, b"rs/").await, copies)
}

/// An app re-sends only what its certificate still sends (Paykit spec 3.1, 3.3, 9). One renewed
/// without `paykit_contacts` queues no re-send of its request or of its cancellation of it, nor
/// does one that keeps `paykit_contacts` and `paykit_pay` but no longer sells: the cancellation
/// was the payee's.
#[tokio::test]
async fn test_resend_not_queued_once_the_certificate_no_longer_sends_the_message() {
    for renewed in [AppScopes::new().allowance(), AppScopes::new().pay()] {
        assert_eq!(answered_after_a_renewal(renewed).await, (0, 0));
    }
}

#[tokio::test]
async fn test_resend_goes_while_the_renewed_certificate_still_sends_the_message() {
    let renewed = AppScopes::new().request();
    assert_eq!(answered_after_a_renewal(renewed).await, (2, 2));
}
