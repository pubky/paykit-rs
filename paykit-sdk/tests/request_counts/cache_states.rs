//! The three core actions, sending a request, receiving one and paying one, in the cache
//! states Paykit spec 14's targets depend on. `scenarios.rs` counts a new peer
//! (`send_request_first_contact`, `receive_first_from_new_sender`,
//! `pay_request_first_payee`), the warm state (`*_warm`) and a payee whose `identity.json`
//! and deny list copies are both older than 10 minutes (`pay_request_stale_payee`). This
//! file adds, each after a warm-up of one request sent, received and paid:
//!
//! - the copy of the peer's `identity.json` older than 10 minutes, the lists fresh;
//! - the copies of the allowlist and deny list older than 10 minutes, the peer's
//!   `identity.json` fresh;
//! - the recipient rotated its receive key since the sender last sent to it (Paykit spec 14,
//!   Receive key rotation): sending, and paying, whose acceptance and proof go to the payee.
//!   Receiving costs the recipient nothing more: the sender seals again.
//!
//! It also counts a payment the wallet holds no Private Payment List for, which asks for one: with
//! the copies of the payee's `identity.json` and of the deny list both older than 10 minutes, and
//! of the first request of a new seller. Run in turns as the bindings run it, it makes the
//! requests of one call: nothing is asked of the payee before the list request itself.
//!
//! Two states change none of the three, so they have no files: no service time taken in the
//! last 60 seconds (61 seconds before each action), and a handle just loaded with
//! `Paykit::load` over the same store, the action its first step. Counted after the same
//! warm-up, each gave the requests, rounds and store calls of the same steps without it. A
//! service time older than 60 seconds is read again only by a payment without a request
//! (Paykit spec 8.4).
//!
//! Each action's `what:` line states its clock schedule.

use paykit_lib::bodies::RequestDestination;
use paykit_sdk::{PayOptions, PayeeLookUp, PayeeTurn, Paykit, Refusal, RequestRef};

use crate::lab::{on_both_backends, Checkout, Lab};
use crate::report::Action;
use crate::scenarios::{
    invoice, paid, pay_measured, receive_measured, request_received, send_measured,
};
use crate::TestResult;

const SEND_REQUEST_STALE_PEER_IDENTITY: Action = Action {
    name: "send_request_stale_peer_identity",
    what: "the shop sends a request to a payer it sent to before, its copy of the payer's identity.json older than 10 minutes and its lists fresh; clock: 11 minutes after the warm-up, both apps receive with nothing waiting, which reads their lists, then the shop sends",
    window: false,
    store_bytes_vary: false,
};
const RECEIVE_STALE_PEER_IDENTITY: Action = Action {
    name: "receive_stale_peer_identity",
    what: "the wallet receives a request from a seller it heard from before, its copy of the seller's identity.json older than 10 minutes and its lists fresh; clock: right after send_request_stale_peer_identity",
    window: false,
    store_bytes_vary: false,
};
const PAY_REQUEST_STALE_PEER_IDENTITY: Action = Action {
    name: "pay_request_stale_peer_identity",
    what: "the wallet pays a seller it paid before, its copy of the seller's identity.json older than 10 minutes and its lists fresh; clock: 11 minutes after receive_stale_peer_identity, both apps receive with nothing waiting, which reads their lists, then the wallet pays",
    window: false,
    store_bytes_vary: false,
};
const SEND_REQUEST_STALE_LISTS: Action = Action {
    name: "send_request_stale_lists",
    what: "the shop sends a request to a payer it sent to before, its copies of the allowlist and deny list older than 10 minutes and of the payer's identity.json fresh; clock: 11 minutes after the warm-up, each app reads its peer's identity.json again (App::identity_of), then the shop sends",
    window: false,
    store_bytes_vary: false,
};
const RECEIVE_STALE_LISTS: Action = Action {
    name: "receive_stale_lists",
    what: "the wallet receives a request from a seller it heard from before, its copies of the allowlist and deny list older than 10 minutes and of the seller's identity.json fresh; clock: right after send_request_stale_lists",
    window: false,
    store_bytes_vary: false,
};
const PAY_REQUEST_STALE_LISTS: Action = Action {
    name: "pay_request_stale_lists",
    what: "the wallet pays a seller it paid before, its copies of the allowlist and deny list older than 10 minutes and of the seller's identity.json fresh; clock: 11 minutes after receive_stale_lists, each app reads its peer's identity.json again (App::identity_of), then the wallet pays",
    window: false,
    store_bytes_vary: false,
};
const SEND_REQUEST_AFTER_KEY_ROTATION: Action = Action {
    name: "send_request_after_key_rotation",
    what: "the shop sends a request to a payer it sent to before, whose wallet rotated its receive key since (App::rotate): the shop's copy of the payer's directory predates the rotation; clock: right after the warm-up and the rotation",
    window: false,
    store_bytes_vary: false,
};
const PAY_REQUEST_AFTER_KEY_ROTATION: Action = Action {
    name: "pay_request_after_key_rotation",
    what: "the wallet pays a seller it paid before, whose shop rotated its receive key since (App::rotate): the wallet's copy of the seller's directory predates the rotation; clock: right after send_request_after_key_rotation, the wallet's receive of that request and the rotation",
    window: false,
    store_bytes_vary: false,
};
const PAY_REQUEST_WITHOUT_LIST_STALE_PAYEE: Action = Action {
    name: "pay_request_without_list_stale_payee",
    what: "the user pays a request that names no destination while the wallet holds no Private Payment List of the seller's: the payment, run in turns (Paykit::payee_turn), asks the seller for one and answers that it waits; the wallet's copies of the seller's identity.json and of its own deny list are older than 10 minutes; clock: 11 minutes after the wallet received the request",
    window: false,
    store_bytes_vary: false,
};
const PAY_REQUEST_WITHOUT_LIST_FIRST_PAYEE: Action = Action {
    name: "pay_request_without_list_first_payee",
    what: "the user pays the first request of a new seller, which names no destination, while the wallet holds no Private Payment List of the seller's: the payment, run in turns (Paykit::payee_turn), asks the seller for one and answers that it waits; clock: right after the wallet received the request",
    window: false,
    store_bytes_vary: false,
};

/// Older than the 10 minutes a copy of an `identity.json` or of the lists counts as fresh
/// (Paykit spec 7.2, 8.1).
const STALE_MS: u64 = 11 * 60_000;

#[tokio::test]
async fn test_request_counts_stale_peer_identity_matches_observed() -> TestResult {
    on_both_backends(stale_peer_identity).await
}

#[tokio::test]
async fn test_request_counts_stale_lists_match_observed() -> TestResult {
    on_both_backends(stale_lists).await
}

#[tokio::test]
async fn test_request_counts_key_rotation_matches_observed() -> TestResult {
    on_both_backends(key_rotation).await
}

#[tokio::test]
async fn test_request_counts_payment_without_a_list_matches_observed() -> TestResult {
    on_both_backends(payment_without_a_list).await?;
    on_both_backends(payment_without_a_list_of_a_new_seller).await
}

/// A checkout past its first contact and its first payment: the shop sent the wallet a
/// request, the wallet received and paid it, and each took what the other sent back.
async fn warm_checkout(lab: &Lab) -> TestResult<Checkout> {
    let mut checkout = Box::pin(lab.checkout(true)).await?;
    Box::pin(warm_up(&mut checkout.wallet, &mut checkout.shop)).await?;
    Ok(checkout)
}

/// The shop sends the wallet a request, the wallet receives and pays it, and each takes
/// what the other sent back: past their first contact and their first payment.
pub async fn warm_up(wallet: &mut Paykit, shop: &mut Paykit) -> TestResult {
    let first = Box::pin(request_received(wallet, shop, "order-1")).await?;
    Box::pin(paid(wallet, &first)).await?;
    Box::pin(shop.receive(None)).await?;
    Box::pin(wallet.receive(None)).await?;
    Ok(())
}

/// The copy of the peer's `identity.json` older than 10 minutes, the lists fresh: a receive
/// with nothing waiting reads the lists again.
async fn stale_peer_identity(lab: &Lab) -> TestResult {
    let actions = [
        &SEND_REQUEST_STALE_PEER_IDENTITY,
        &RECEIVE_STALE_PEER_IDENTITY,
        &PAY_REQUEST_STALE_PEER_IDENTITY,
    ];
    Box::pin(stale_send_receive_pay(
        lab,
        actions,
        async |wallet: &mut Paykit, shop: &mut Paykit| {
            Box::pin(shop.receive(None)).await?;
            Box::pin(wallet.receive(None)).await?;
            Ok(())
        },
    ))
    .await
}

/// The copies of the lists older than 10 minutes, the peer's `identity.json` fresh: each
/// app reads its peer's `identity.json` again.
async fn stale_lists(lab: &Lab) -> TestResult {
    let actions = [
        &SEND_REQUEST_STALE_LISTS,
        &RECEIVE_STALE_LISTS,
        &PAY_REQUEST_STALE_LISTS,
    ];
    Box::pin(stale_send_receive_pay(
        lab,
        actions,
        async |wallet: &mut Paykit, shop: &mut Paykit| {
            let (payer_id, seller_id) = (wallet.identity(), shop.identity());
            Box::pin(shop.app_mut().identity_of(&payer_id, true)).await?;
            Box::pin(wallet.app_mut().identity_of(&seller_id, true)).await?;
            Ok(())
        },
    ))
    .await
}

/// After a warm checkout, 11 minutes pass and `refresh` brings back up to date the copies
/// the state keeps fresh; the shop sends a request and the wallet receives it; then 11
/// minutes and `refresh` again, and the wallet pays it.
async fn stale_send_receive_pay(
    lab: &Lab,
    [send, receive, pay]: [&Action; 3],
    refresh: impl AsyncFn(&mut Paykit, &mut Paykit) -> TestResult,
) -> TestResult {
    let mut checkout = Box::pin(warm_checkout(lab)).await?;
    let (wallet, shop) = (&mut checkout.wallet, &mut checkout.shop);

    lab.world.advance_ms(STALE_MS);
    refresh(wallet, shop).await?;
    let draft = invoice("0.0003", "order-2", "lnbc-2")?;
    let sent = Box::pin(send_measured(lab, send, shop, wallet.identity(), draft)).await?;
    Box::pin(receive_measured(lab, receive, wallet, &sent)).await?;
    let request = sent.request.ok_or("the request was not recorded")?;

    lab.world.advance_ms(STALE_MS);
    refresh(wallet, shop).await?;
    Box::pin(pay_measured(lab, pay, wallet, &request)).await
}

/// The recipient rotated its receive key since its counterparty last sent to it: the wallet
/// before the shop sends, and the shop before the wallet pays and sends it the acceptance
/// and the proof.
async fn key_rotation(lab: &Lab) -> TestResult {
    let mut checkout = Box::pin(warm_checkout(lab)).await?;
    let (wallet, shop) = (&mut checkout.wallet, &mut checkout.shop);
    assert!(
        Box::pin(wallet.app_mut().rotate()).await?,
        "the wallet's rotation was discarded"
    );
    let draft = invoice("0.0003", "order-2", "lnbc-2")?;
    let sent = Box::pin(send_measured(
        lab,
        &SEND_REQUEST_AFTER_KEY_ROTATION,
        shop,
        wallet.identity(),
        draft,
    ))
    .await?;
    let read = Box::pin(wallet.receive(None)).await?;
    assert!(read.applied.contains(&sent.msg_id), "{read:?}");
    assert!(
        Box::pin(shop.app_mut().rotate()).await?,
        "the shop's rotation was discarded"
    );
    let request = sent.request.ok_or("the request was not recorded")?;
    Box::pin(pay_measured(
        lab,
        &PAY_REQUEST_AFTER_KEY_ROTATION,
        wallet,
        &request,
    ))
    .await
}

async fn payment_without_a_list(lab: &Lab) -> TestResult {
    let warm = Box::pin(warm_checkout(lab)).await?;
    let action = &PAY_REQUEST_WITHOUT_LIST_STALE_PAYEE;
    Box::pin(paid_without_a_list(lab, warm, action, STALE_MS)).await
}

async fn payment_without_a_list_of_a_new_seller(lab: &Lab) -> TestResult {
    let new = Box::pin(lab.checkout(true)).await?;
    let action = &PAY_REQUEST_WITHOUT_LIST_FIRST_PAYEE;
    Box::pin(paid_without_a_list(lab, new, action, 0)).await
}

/// The wallet receives a request that names no destination, and `after_ms` later the user pays it
/// with no list of the seller's held.
async fn paid_without_a_list(
    lab: &Lab,
    mut checkout: Checkout,
    action: &Action,
    after_ms: u64,
) -> TestResult {
    let (wallet, shop) = (&mut checkout.wallet, &mut checkout.shop);
    let mut draft = invoice("0.0003", "order-2", "lnbc-2")?;
    draft.destination = RequestDestination::Any;
    let sent = Box::pin(shop.send_request(wallet.identity(), draft)).await?;
    let read = Box::pin(wallet.receive(None)).await?;
    assert!(read.applied.contains(&sent.msg_id), "{read:?}");
    let request = sent.request.ok_or("the request was not recorded")?;

    lab.world.advance_ms(after_ms);
    Box::pin(lab.measure(action, waits_for_a_list(wallet, request))).await
}

/// The wallet pays `request` in turns, as a host does, and is told that it waits for a list.
async fn waits_for_a_list(wallet: &mut Paykit, request: RequestRef) -> TestResult {
    let mut look_up = PayeeLookUp::default();
    loop {
        let turn = Box::pin(wallet.payee_turn(look_up, move |app| {
            Box::pin(async move { app.pay_request(&request, PayOptions::default()).await })
        }));
        look_up = match turn.await {
            PayeeTurn::Ask(ask) => Box::pin(ask.ask()).await,
            PayeeTurn::Done(paid) => {
                let refused = paid.outcome.expect_err("no list is held");
                let waits = matches!(refused.refusal(), Some(Refusal::WaitingForList { .. }));
                assert!(waits, "{refused:?}");
                return Ok(());
            }
        };
    }
}
