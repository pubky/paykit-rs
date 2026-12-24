//! One request read by itself: its view is its entry in the list, field by field, for each
//! kind of request, in a wallet that holds the others too.

use paykit_sdk::{PayOptions, PayOutcome, Refusal, RequestRef, RequestStatus, StoppedBy};
use pubky_dispatch_client::clock::Clock;

use crate::blocked_return::contacts_wallet;
use crate::common::{as_listed, draft, store, World};
use crate::period_payments::{by_user, january, monthly, requested};

#[tokio::test]
async fn test_one_request_reads_as_its_entry_in_the_list() {
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut shop = w.shop().await;
    let one_time = || draft("1", w.clock.now_ms());
    let open = requested(&w, &mut shop, &mut wallet, one_time()).await;
    let paid = requested(&w, &mut shop, &mut wallet, one_time()).await;
    let rejected = requested(&w, &mut shop, &mut wallet, one_time()).await;
    let cancelled = requested(&w, &mut shop, &mut wallet, one_time()).await;
    let offered = requested(&w, &mut shop, &mut wallet, monthly()).await;
    let ended = requested(&w, &mut shop, &mut wallet, monthly()).await;
    let subscribed = requested(&w, &mut shop, &mut wallet, monthly()).await;

    let outcome = wallet
        .pay_request(&paid, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    wallet.reject_request(&rejected, None).await.unwrap();
    for request in [&ended, &subscribed] {
        wallet.accept_subscription(request).await.unwrap();
    }
    wallet
        .cancel_request(&ended, Some("moved".into()))
        .await
        .unwrap();
    let outcome = by_user(&mut wallet, &subscribed, january(), PayOptions::default())
        .await
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    let sale = |request: &RequestRef| {
        let mut held = sales.iter();
        held.find(|sale| sale.request_hash == Some(request.request_hash))
            .unwrap()
            .record
    };
    assert!(shop.confirm_payment(&sale(&paid)).await.unwrap().is_some());
    shop.cancel_sent_request(&sale(&cancelled), Some("sold out".into()))
        .await
        .unwrap();
    wallet.receive(None).await.unwrap();

    assert_eq!(wallet.requests().await.unwrap().len(), 7);
    let view = as_listed(&wallet, &open).await;
    assert_eq!(view.status, RequestStatus::Open);
    let view = as_listed(&wallet, &paid).await;
    assert_eq!(view.status, RequestStatus::Paid);
    assert!(view.receipt.is_some() && view.periods.is_empty());
    let view = as_listed(&wallet, &rejected).await;
    assert_eq!(view.status, RequestStatus::Rejected);
    assert_eq!(view.stopped_by, Some(StoppedBy::Payer));
    let view = as_listed(&wallet, &cancelled).await;
    assert_eq!(view.status, RequestStatus::Cancelled);
    assert_eq!(view.stopped_by, Some(StoppedBy::Payee));
    assert_eq!(view.stop_reason.as_deref(), Some("sold out"));
    let view = as_listed(&wallet, &offered).await;
    assert_eq!(view.status, RequestStatus::Open);
    let view = as_listed(&wallet, &ended).await;
    assert_eq!(view.status, RequestStatus::Cancelled);
    let view = as_listed(&wallet, &subscribed).await;
    assert_eq!(view.status, RequestStatus::Subscribed);
    assert!(
        matches!(view.periods.as_slice(), [period]
            if period.paid && period.billing_period == january()),
        "{view:?}"
    );

    // The deny list pauses what is still open, of either kind.
    wallet.block(&w.bob_id()).await.unwrap();
    for request in [&open, &offered, &subscribed] {
        let view = as_listed(&wallet, request).await;
        assert_eq!(view.status, RequestStatus::Blocked);
    }
    for request in [&paid, &rejected, &cancelled, &ended] {
        let view = as_listed(&wallet, request).await;
        assert_ne!(view.status, RequestStatus::Blocked);
    }
}

#[tokio::test]
async fn test_one_request_unknown_is_not_found() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let held = requested(&w, &mut shop, &mut wallet, draft("1", w.clock.now_ms())).await;
    let other_hash = RequestRef {
        request_hash: [7; 32],
        ..held
    };
    let other_payee = RequestRef {
        payee: w.carol_id(),
        ..held
    };
    for unknown in [other_hash, other_payee] {
        let refused = wallet.request(&unknown).await.unwrap_err();
        assert_eq!(refused.refusal(), Some(&Refusal::NotFound), "{refused:?}");
    }
}
