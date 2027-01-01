//! An app that the identity's signer removed, or that the Dispatch takes no more for another reason
//! (Dispatch spec 12.2).

use super::payments::Payer;
use super::*;
use crate::test_world::{acknowledge, give_up_a_message, reject, unacknowledged};
use paykit_sdk::{MessageDelivery, RequestStatus};
use pubky_dispatch_client::app::{AppError, AppEvent, Refusal as AppRefusal};
use pubky_dispatch_client::testing::{Seeds, TestIdentity};

#[track_caller]
pub(super) fn code<T: std::fmt::Debug>(told: Result<T, WalletError>) -> String {
    told.unwrap_err().failure().unwrap().code.clone()
}

/// The client takes the app for removed, as the Dispatch told it.
fn gone() -> WalletError {
    AppError::Refused(AppRefusal::Gone).into()
}

fn conflict() -> WalletError {
    PaykitError::Conflict("changed meanwhile".into()).into()
}

/// A call that fails with the error it is given.
type Failing = fn(&World, fn() -> WalletError) -> BoxFuture<'static, Result<(), WalletError>>;

/// One of each kind that needs the signer's approval.
const NEED_APPROVAL: [Failing; 3] = [
    |w, error| {
        let call = w
            .driver
            .call(move |_| Box::pin(async move { Err(error()) }));
        Box::pin(call)
    },
    |w, error| {
        let pay = w.driver.pay(move |_| Box::pin(async move { Err(error()) }));
        // The refusal of a removed app is the payment's own answer.
        Box::pin(async move { pay.await?.outcome.map(drop) })
    },
    |w, error| {
        let preview = w
            .driver
            .with_payee(move |_| Box::pin(async move { Err(error()) }));
        Box::pin(preview)
    },
];

/// One of each kind that needs none.
const NEED_NONE: [Failing; 3] = [
    |w, error| {
        let read = w
            .driver
            .read(move |_| Box::pin(async move { Err(error()) }));
        Box::pin(read)
    },
    |w, error| {
        let tidy = w
            .driver
            .tidy(move |_| Box::pin(async move { Err(error()) }));
        Box::pin(tidy)
    },
    |w, error| {
        let turn = w
            .driver
            .shared
            .turn(move |_| Box::pin(async move { Err(error()) }));
        Box::pin(turn)
    },
];

#[tokio::test]
async fn test_driver_call_of_every_kind_finds_a_removal_behind_its_error() {
    for failing in NEED_APPROVAL.iter().chain(&NEED_NONE) {
        let w = World::new();
        w.books.lock().unwrap().removed = true;
        // An error that says nothing of the app asks for no removal.
        assert_eq!(code(failing(&w, conflict).await), "conflict");
        assert!(w.log().is_empty());
        assert_eq!(code(failing(&w, gone).await), "app_removed");
        assert_eq!(w.log(), ["confirm"]);
    }
}

#[tokio::test]
async fn test_driver_error_of_an_app_still_approved_stays_as_it_was() {
    for failing in NEED_APPROVAL.iter().chain(&NEED_NONE) {
        let w = World::new();
        assert_eq!(code(failing(&w, gone).await), "gone");
        w.note("after").await.unwrap().unwrap();
        assert_eq!(w.log(), ["confirm", "after"]);
    }
}

#[tokio::test]
async fn test_driver_pay_refused_to_an_app_still_approved_is_no_answer_of_the_payment() {
    let w = World::new();
    let paid = w.driver.pay(|_| Box::pin(async { Err(gone()) }));
    assert_eq!(code(paid.await), "gone");
}

#[tokio::test]
async fn test_driver_runs_only_calls_that_need_no_approval_in_a_removed_app() {
    let w = World::new();
    w.books.lock().unwrap().removal_known = true;
    for refused in NEED_APPROVAL {
        assert_eq!(code(refused(&w, conflict).await), "app_removed");
    }
    for runs in NEED_NONE {
        assert_eq!(code(runs(&w, conflict).await), "conflict");
    }
    assert!(w.log().is_empty());
}

#[tokio::test]
async fn test_driver_read_of_the_feed_is_refused_in_a_removed_app_and_leaves_the_rest_to_the_sdk() {
    let w = World::new();
    let read = || {
        let shared = &w.driver.shared;
        shared.read_feed(|_, _| -> BoxFuture<'_, Result<(), _>> { Box::pin(async { Err(gone()) }) })
    };
    // The SDK's receive has looked for a removal behind its error already.
    assert_eq!(code(read().await), "gone");
    w.books.lock().unwrap().removal_known = true;
    assert_eq!(code(read().await), "app_removed");
    assert!(w.log().is_empty());
}

/// A call made on the Dispatch client itself, which the Dispatch answers.
pub(super) fn invite(driver: &Driver) -> impl Future<Output = Result<(), WalletError>> + Send {
    let peer = TestIdentity::new(&Seeds::default(), "stranger").public();
    driver.call(move |wallet| {
        Box::pin(async move {
            wallet.app_mut().invite(&peer).await?;
            Ok(())
        })
    })
}

#[tokio::test]
async fn test_driver_removal_is_told_by_the_call_that_met_it_and_those_behind_it() {
    let p = Payer::new().await;
    p.world.remove(p.app);
    // All of them wait in the queue before the Dispatch answers the first.
    let met = invite(&p.driver);
    let behind = p
        .driver
        .call(|_| -> BoxFuture<'_, Result<(), _>> { panic!("it ran") });
    let receive = p.driver.receive();
    assert_eq!(code(met.await), "app_removed");
    assert_eq!(code(behind.await), "app_removed");
    assert_eq!(code(receive.await), "app_removed");
    assert_eq!(p.status().await, RequestStatus::Open);
    let paid = p.pay().await.await.unwrap().unwrap();
    assert_eq!(code(paid.outcome), "app_removed");
    assert_eq!(p.host.method.paid_for(), []);
}

#[tokio::test]
async fn test_driver_removed_app_acknowledges_its_events() {
    let p = Payer::new().await;
    give_up_a_message(&p.driver, p.world.request).await;
    p.world.remove(p.app);
    assert_eq!(code(invite(&p.driver).await), "app_removed");

    let events = unacknowledged(&p.driver).await;
    let last = events.iter().filter_map(AppEvent::id).next_back();
    let last = last.expect("an event waits for an acknowledgement");
    acknowledge(&p.driver, last).await;
    assert_eq!(unacknowledged(&p.driver).await, []);
}

#[tokio::test]
async fn test_driver_removed_app_tells_where_its_message_stands() {
    let p = Payer::new().await;
    let msg_id = reject(&p.driver, p.world.request).await.unwrap();
    p.world.remove(p.app);
    assert_eq!(code(invite(&p.driver).await), "app_removed");
    let told = p.driver.message_delivery_after_try(msg_id).await.unwrap();
    assert!(
        matches!(told, Some(MessageDelivery::Accepted { .. })),
        "{told:?}"
    );
}

#[tokio::test]
async fn test_driver_dispatch_that_refuses_a_listed_app_removes_nothing() {
    let p = Payer::new().await;
    // The signer's document still lists the app.
    p.world.revoke(p.app);
    assert_eq!(code(invite(&p.driver).await), "dispatch_not_current");
    let runs = p.driver.call(|_| Box::pin(async { Ok(()) }));
    runs.await.unwrap();
    assert_eq!(p.status().await, RequestStatus::Open);
}
