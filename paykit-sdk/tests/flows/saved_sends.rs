//! What the user does while their Dispatch doesn't answer: the first call is saved after its
//! try, each later one at once behind it, and all go by themselves, once each and in order
//! (Dispatch spec 8.2, 11).

use std::sync::{Arc, Mutex};

use paykit_sdk::rail::Behaviour;
use paykit_sdk::{
    AllowanceRole, AppScopes, MessageDelivery, PayOptions, PayOutcome, Paykit, Refusal, RequestRef,
    RequestStatus, UserConfirmed,
};
use pubky_dispatch_client::app::{AppError, AppEvent, KeptBatchStatus};
use pubky_dispatch_client::clock::{Clock, TestClock};
use pubky_dispatch_client::testing::TestSigner;
use pubky_dispatch_client::transport::{BoxFuture, Request, Response, Transport, TransportError};

use crate::allowances::{accepted, alice_app, proposed, shop, terms};
use crate::common::{draft, request_from, World, ALICE_ORIGIN, BOB_ORIGIN};
use crate::periods::{january, monthly};
use crate::removed_app::remove;

/// A Dispatch that takes the requests whose path holds `part`, while it is set, applies nothing
/// and never answers. It counts them. The others take a moment each: messages queued at one
/// moment have no order.
struct Stall {
    inner: Arc<dyn Transport>,
    clock: Arc<TestClock>,
    part: Mutex<Option<&'static str>>,
    taken: Mutex<usize>,
}

impl Transport for Stall {
    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        Box::pin(async move {
            let part = *self.part.lock().unwrap();
            if part.is_some_and(|part| request.path_and_query.contains(part)) {
                *self.taken.lock().unwrap() += 1;
                return Err(TransportError::Timeout);
            }
            self.clock.advance_ms(1);
            self.inner.send(request).await
        })
    }
}

impl Stall {
    /// In front of the Dispatch of `signer` at `origin`, for the apps joined and to join.
    fn before(w: &World, signer: &TestSigner, origin: &str) -> Arc<Self> {
        let stall = Arc::new(Self {
            inner: signer.dispatch().transport(),
            clock: Arc::clone(&w.clock),
            part: Mutex::new(None),
            taken: Mutex::new(0),
        });
        w.router
            .add(origin, Arc::clone(&stall) as Arc<dyn Transport>);
        stall
    }

    fn set(&self, part: Option<&'static str>) {
        *self.part.lock().unwrap() = part;
    }

    /// The requests taken since the last call.
    fn taken(&self) -> usize {
        std::mem::take(&mut *self.taken.lock().unwrap())
    }
}

/// Every request.
const ALL: Option<&str> = Some("");
/// The writes alone: a proposal reads before it writes.
const WRITES: Option<&str> = Some("/ops");

/// The batch that saves the message `msg_id`. The next send comes a moment later, as a user's
/// does.
async fn batch_of(w: &World, app: &Paykit, msg_id: &str) -> [u8; 16] {
    w.clock.advance_ms(1);
    match app.message_delivery(msg_id).await.unwrap() {
        Some(MessageDelivery::Kept { batch_id }) => batch_id,
        other => panic!("not saved: {other:?}"),
    }
}

/// [`batch_of`] for a call that answered `delivery`, which says the same.
async fn saved(w: &World, app: &Paykit, msg_id: &str, delivery: &MessageDelivery) -> [u8; 16] {
    let batch_id = batch_of(w, app, msg_id).await;
    assert_eq!(delivery, &MessageDelivery::Kept { batch_id });
    batch_id
}

/// Assert that each of `batches` is still saved, or, with `went`, that each was applied.
async fn assert_batches(app: &Paykit, batches: &[[u8; 16]], went: bool) {
    for batch in batches {
        let status = app.app().kept_batch(*batch).await.unwrap();
        let as_told = match &status {
            Some(KeptBatchStatus::Kept { .. }) => !went,
            Some(KeptBatchStatus::Applied { .. }) => went,
            _ => false,
        };
        assert!(as_told, "{status:?}");
    }
}

/// Send `batches`, as a host does right after a call that saved one, and assert that each of
/// `messages` was accepted.
async fn send_saved(app: &mut Paykit, batches: &[[u8; 16]], messages: &[String]) {
    assert_batches(app, batches, false).await;
    while app.kept_to_send() {
        app.send_kept().await.unwrap();
    }
    assert_batches(app, batches, true).await;
    for msg_id in messages {
        let told = app.message_delivery(msg_id).await.unwrap();
        assert!(
            matches!(told, Some(MessageDelivery::Accepted { .. })),
            "{told:?}"
        );
    }
}

/// The kinds of the messages `app` receives, in order.
pub(crate) async fn received(app: &mut Paykit) -> Vec<String> {
    let mut kinds = Vec::new();
    loop {
        let read = app.receive(None).await.unwrap().report;
        kinds.extend(read.events.into_iter().filter_map(|event| match event {
            AppEvent::MessageReceived { kind, .. } => Some(kind),
            _ => None,
        }));
        if !read.more {
            return kinds;
        }
    }
}

/// A payee sends two requests, cancels an earlier one and proposes an Allowance in one stall.
/// All of it reaches the payer once, in order.
#[tokio::test]
async fn test_saved_sends_of_a_payee_go_once_in_order() {
    let w = World::new();
    let scopes = AppScopes::new().pay().allowance().build().unwrap();
    let mut wallet = Box::pin(alice_app(&w, "wallet", scopes)).await;
    let mut shop = Box::pin(shop(&w)).await;
    let earlier = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    let sale = shop.payee_activity().await.unwrap()[0].record;
    assert_eq!(received(&mut wallet).await, ["paykit.payment_request"]);

    let stall = Stall::before(&w, &w.bob, BOB_ORIGIN);
    stall.set(ALL);
    let (mut messages, mut batches) = (Vec::new(), Vec::new());
    for value in ["2", "3"] {
        let draft = draft(value, w.clock.now_ms());
        let sent = shop.send_request(w.alice_id(), draft).await.unwrap();
        assert!(sent.request.is_some());
        batches.push(saved(&w, &shop, &sent.msg_id, &sent.delivery).await);
        // The first is tried, the second only saved.
        assert_eq!(stall.taken() == 0, !messages.is_empty());
        assert_eq!(shop.kept_to_send(), !messages.is_empty());
        messages.push(sent.msg_id);
    }
    let error = shop.cancel_sent_request(&sale, None).await.unwrap_err();
    batches.push(error.kept_batch().expect("the cancellation is saved"));
    w.clock.advance_ms(1);
    assert_eq!(stall.taken(), 0);
    stall.set(WRITES);
    let sent = Box::pin(shop.propose_allowance(w.alice_id(), AllowanceRole::Allowee, terms()))
        .await
        .unwrap();
    batches.push(saved(&w, &shop, &sent.msg_id, &sent.delivery).await);
    messages.push(sent.msg_id);
    // A proposal reads first, which tries the first saved batch.
    assert_eq!(stall.taken(), 1);

    stall.set(None);
    send_saved(&mut shop, &batches, &messages).await;
    assert_eq!(
        received(&mut wallet).await,
        [
            "paykit.payment_request",
            "paykit.payment_request",
            "paykit.payment_request_cancellation",
            "paykit.allowance_proposal",
        ]
    );
    assert_eq!(
        wallet.request(&earlier).await.unwrap().status,
        RequestStatus::Cancelled
    );
    assert!(received(&mut wallet).await.is_empty());
}

/// Alice's wallet that pays and holds an Allowance with bob's shop, three subscriptions the shop
/// asks for, and the wallet's record of the Allowance.
async fn payer(w: &World) -> (Paykit, Paykit, [RequestRef; 3], [u8; 32]) {
    let mut shop = Box::pin(shop(w)).await;
    let scopes = AppScopes::new().pay().allowance_execute().build().unwrap();
    let mut wallet = Box::pin(alice_app(w, "wallet", scopes)).await;
    let (theirs, mine) = Box::pin(proposed(w, &mut shop, &mut wallet)).await;
    Box::pin(accepted(w, &mut wallet, &mine, &mut shop, &theirs)).await;
    let mut requests = Vec::new();
    for _ in 0..3 {
        let draft = monthly(w.clock.now_ms(), None);
        requests.push(request_from(&mut shop, w.alice_id(), draft).await);
    }
    received(&mut wallet).await;
    received(&mut shop).await;
    (shop, wallet, requests.try_into().unwrap(), mine)
}

/// A payer accepts two subscriptions, cancels a third, ends an Allowance and proposes another
/// in one stall. All of it reaches the payee once, in order.
#[tokio::test]
async fn test_saved_sends_of_a_payer_go_once_in_order() {
    let w = World::new();
    let (mut shop, mut wallet, requests, allowance) = Box::pin(payer(&w)).await;
    let [accepted @ .., subscribed] = &requests;
    wallet.accept_subscription(subscribed).await.unwrap();
    received(&mut shop).await;
    let stall = Stall::before(&w, &w.alice, ALICE_ORIGIN);
    stall.set(ALL);
    let (mut messages, mut batches) = (Vec::new(), Vec::new());
    for request in accepted {
        let sent = wallet.accept_subscription(request).await.unwrap();
        batches.push(saved(&w, &wallet, &sent.msg_id, &sent.delivery).await);
        assert_eq!(stall.taken() == 0, !messages.is_empty());
        messages.push(sent.msg_id);
    }
    let error = wallet.cancel_request(subscribed, None).await.unwrap_err();
    batches.push(error.kept_batch().expect("the cancellation is saved"));
    w.clock.advance_ms(1);
    let ended = Box::pin(wallet.end_allowance(&allowance)).await.unwrap();
    batches.push(batch_of(&w, &wallet, &ended).await);
    messages.push(ended);
    assert_eq!(stall.taken(), 0);
    stall.set(WRITES);
    let confirmed = UserConfirmed::new();
    let sent = Box::pin(wallet.propose_executable_allowance(w.bob_id(), terms(), confirmed))
        .await
        .unwrap();
    batches.push(saved(&w, &wallet, &sent.msg_id, &sent.delivery).await);
    messages.push(sent.msg_id);
    // A proposal reads first, which tries the first saved batch.
    assert_eq!(stall.taken(), 1);

    stall.set(None);
    send_saved(&mut wallet, &batches, &messages).await;
    assert_eq!(
        received(&mut shop).await,
        [
            "paykit.payment_request_acceptance",
            "paykit.payment_request_acceptance",
            "paykit.payment_request_cancellation",
            "paykit.allowance_end",
            "paykit.allowance_proposal",
        ]
    );
    assert!(received(&mut shop).await.is_empty());
}

/// A cancellation of a subscription whose acceptance is still saved can't be saved behind it:
/// the Dispatch would refuse it. The user is told that nothing of it was, and the same call
/// cancels once the acceptance went.
#[tokio::test]
async fn test_saved_sends_cancellation_over_a_saved_acceptance_is_not_sent() {
    let w = World::new();
    let (mut shop, mut wallet, [request, ..], _) = Box::pin(payer(&w)).await;
    let stall = Stall::before(&w, &w.alice, ALICE_ORIGIN);
    stall.set(ALL);
    let sent = wallet.accept_subscription(&request).await.unwrap();
    let first = saved(&w, &wallet, &sent.msg_id, &sent.delivery).await;
    let error = wallet.cancel_request(&request, None).await.unwrap_err();
    assert!(
        matches!(
            &error,
            paykit_sdk::PaykitError::Client(AppError::Ahead { .. })
        ),
        "{error:?}"
    );
    assert!(error.kept_batch().is_none());
    assert_batches(&wallet, &[first], false).await;
    stall.set(None);
    crate::common::receive_and_send(&mut wallet).await;
    wallet.cancel_request(&request, None).await.unwrap();
    assert_eq!(
        received(&mut shop).await,
        [
            "paykit.payment_request_acceptance",
            "paykit.payment_request_cancellation",
        ]
    );
}

/// A stop is judged by the claims of its payments, which a silent Dispatch doesn't show. It is
/// saved all the same: the rejection and the cancellation of one-time requests, and the
/// cancellation of a subscription with a paid Billing Period.
#[tokio::test]
async fn test_saved_sends_stop_payments_without_their_claims() {
    let w = World::new();
    let mut shop = Box::pin(shop(&w)).await;
    let mut wallet = w.wallet("wallet").await;
    let now = w.clock.now_ms();
    let mut requests = Vec::new();
    for asked in [draft("1", now), draft("2", now), monthly(now, None)] {
        requests.push(request_from(&mut shop, w.alice_id(), asked).await);
    }
    received(&mut wallet).await;
    let [rejected, cancelled, subscription] = requests.try_into().unwrap();
    wallet.accept_subscription(&subscription).await.unwrap();
    let first = january();
    let paid = wallet.pay_period(&subscription, &first, PayOptions::default());
    let paid = Box::pin(paid).await.outcome.unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    received(&mut shop).await;

    let stall = Stall::before(&w, &w.alice, ALICE_ORIGIN);
    stall.set(ALL);
    let mut batches = Vec::new();
    for stopped in 0..3 {
        let stop = match stopped {
            0 => Box::pin(wallet.reject_request(&rejected, None)).await,
            1 => Box::pin(wallet.cancel_request(&cancelled, None)).await,
            _ => Box::pin(wallet.cancel_request(&subscription, None)).await,
        };
        let error = stop.unwrap_err();
        batches.push(error.kept_batch().expect("the stop is saved"));
        w.clock.advance_ms(1);
    }
    for request in [&rejected, &cancelled] {
        assert!(wallet.request(request).await.unwrap().manual_only);
    }
    stall.set(None);
    send_saved(&mut wallet, &batches, &[]).await;
    assert_eq!(
        received(&mut shop).await,
        [
            "paykit.payment_request_rejection",
            "paykit.payment_request_cancellation",
            "paykit.payment_request_cancellation",
        ]
    );
    assert!(received(&mut shop).await.is_empty());
    for (request, status) in [
        (&rejected, RequestStatus::Rejected),
        (&cancelled, RequestStatus::Cancelled),
        (&subscription, RequestStatus::Cancelled),
    ] {
        assert_eq!(wallet.request(request).await.unwrap().status, status);
    }
}

/// The claim as last seen decides then: a request whose payment is under way is neither
/// rejected nor cancelled, and nothing is saved.
#[tokio::test]
async fn test_saved_sends_no_stop_over_a_payment_under_way() {
    let w = World::new();
    let mut shop = Box::pin(shop(&w)).await;
    let mut wallet = w.wallet("wallet").await;
    let asked = draft("1", w.clock.now_ms());
    let request = request_from(&mut shop, w.alice_id(), asked).await;
    received(&mut wallet).await;
    w.rail.next(Behaviour::Hang);
    let paid = wallet.pay_request(&request, PayOptions::default());
    let paid = Box::pin(paid).await.outcome.unwrap();
    assert!(matches!(paid, PayOutcome::Pending { .. }), "{paid:?}");

    let stall = Stall::before(&w, &w.alice, ALICE_ORIGIN);
    stall.set(ALL);
    for reject in [true, false] {
        let stop = if reject {
            Box::pin(wallet.reject_request(&request, None)).await
        } else {
            Box::pin(wallet.cancel_request(&request, None)).await
        };
        let error = stop.unwrap_err();
        assert_eq!(error.refusal(), Some(&Refusal::PaymentInProgress));
    }
    assert!(!wallet.kept_to_send());
}

/// A stall that lasted longer than the app's copy of the deny list counts: the list is read
/// again with the sends, so they don't wait for a receive or a flush.
#[tokio::test]
async fn test_saved_sends_go_after_a_long_stall() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = Box::pin(shop(&w)).await;
    let stall = Stall::before(&w, &w.bob, BOB_ORIGIN);
    stall.set(ALL);
    let (mut messages, mut batches) = (Vec::new(), Vec::new());
    for value in ["1", "2"] {
        let draft = draft(value, w.clock.now_ms());
        let sent = shop.send_request(w.alice_id(), draft).await.unwrap();
        batches.push(saved(&w, &shop, &sent.msg_id, &sent.delivery).await);
        messages.push(sent.msg_id);
    }
    w.clock.advance_ms(paykit_sdk::LISTS_REFRESH_MS);
    stall.set(None);
    send_saved(&mut shop, &batches, &messages).await;
    assert_eq!(
        received(&mut wallet).await,
        ["paykit.payment_request", "paykit.payment_request"]
    );
}

/// A stall goes on past the time the app's copy of the deny list counts: a further request is
/// saved at once, with no read of the list, and reaches the payer once the list is read.
#[tokio::test]
async fn test_saved_sends_request_over_an_old_deny_list() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = Box::pin(shop(&w)).await;
    let stall = Stall::before(&w, &w.bob, BOB_ORIGIN);
    stall.set(ALL);
    let (mut messages, mut batches) = (Vec::new(), Vec::new());
    for value in ["1", "2"] {
        let draft = draft(value, w.clock.now_ms());
        let sent = shop.send_request(w.alice_id(), draft).await.unwrap();
        batches.push(saved(&w, &shop, &sent.msg_id, &sent.delivery).await);
        messages.push(sent.msg_id);
        // Only the first is tried.
        assert_eq!(stall.taken(), usize::from(value == "1"));
        w.clock.advance_ms(paykit_sdk::LISTS_REFRESH_MS);
    }
    assert!(received(&mut wallet).await.is_empty());
    stall.set(None);
    send_saved(&mut shop, &batches, &messages).await;
    assert_eq!(
        received(&mut wallet).await,
        ["paykit.payment_request", "paykit.payment_request"]
    );
}

/// What was saved and can't go yet stays saved: the call that sends it fails for no such
/// reason, and nobody is told to call it again at once. An app opened again sends it with its
/// first receive.
#[tokio::test]
async fn test_saved_sends_that_cannot_go_yet_stay_saved() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let store = crate::common::store();
    let scopes = AppScopes::new().request().build().unwrap();
    let joined = w.join_with(
        &w.bob,
        "shop",
        scopes,
        Default::default(),
        Arc::clone(&store),
    );
    let mut shop = joined.await;
    let stall = Stall::before(&w, &w.bob, BOB_ORIGIN);
    stall.set(ALL);
    let mut batches = Vec::new();
    for value in ["1", "2"] {
        let draft = draft(value, w.clock.now_ms());
        let sent = shop.send_request(w.alice_id(), draft).await.unwrap();
        batches.push(saved(&w, &shop, &sent.msg_id, &sent.delivery).await);
    }
    assert!(shop.kept_to_send());
    shop.send_kept().await.unwrap();
    assert!(!shop.kept_to_send());
    assert_batches(&shop, &batches, false).await;
    assert!(received(&mut wallet).await.is_empty());

    let id = shop.app_id();
    drop(shop);
    stall.set(None);
    let clock = Arc::clone(&w.clock);
    let mut shop = w.load_on_clock(&w.bob, store, id, clock).await;
    assert_batches(&shop, &batches, false).await;
    crate::common::receive_and_send(&mut shop).await;
    assert_eq!(
        received(&mut wallet).await,
        ["paykit.payment_request", "paykit.payment_request"]
    );
}

/// A subscription's acceptance is saved while the Dispatch doesn't answer, and then the wallet is
/// restored in place from a backup from before it read the request, which holds the request (Paykit
/// spec 7.2). The acceptance doesn't go behind that hold: nothing of it is left to send, and the
/// payee gets one only once the user let the request go on and accepted again.
#[tokio::test]
async fn test_saved_sends_before_a_restore_in_place_do_not_pass_its_hold() {
    let w = World::new();
    let storage = crate::common::store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&storage)).await;
    let mut shop = w.shop().await;
    let backup = wallet.backup().await.unwrap();
    let draft = monthly(w.clock.now_ms(), None);
    let request = request_from(&mut shop, w.alice_id(), draft).await;
    received(&mut wallet).await;
    wallet.app_mut().flush_cursor().await.unwrap();
    let stall = Stall::before(&w, &w.alice, ALICE_ORIGIN);
    stall.set(ALL);
    let sent = wallet.accept_subscription(&request).await.unwrap();
    let batch = saved(&w, &wallet, &sent.msg_id, &sent.delivery).await;
    assert_batches(&wallet, &[batch], false).await;
    stall.set(None);
    drop(wallet);
    let mut wallet = Paykit::restore(
        w.env(&w.alice, storage),
        Default::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    assert!(!wallet.kept_to_send());
    received(&mut wallet).await;
    wallet.send_kept().await.unwrap();
    crate::common::receive_and_send(&mut wallet).await;
    assert_eq!(wallet.app().kept_batch(batch).await.unwrap(), None);
    let view = wallet.request(&request).await.unwrap();
    assert_eq!(view.status, RequestStatus::Held);
    let acceptance = String::from("paykit.payment_request_acceptance");
    assert!(!received(&mut shop).await.contains(&acceptance));

    let held = crate::common::held(&wallet, &request).await;
    let confirmed = UserConfirmed::new();
    wallet
        .confirm_possibly_cancelled(&request, &held, confirmed)
        .await
        .unwrap();
    wallet.accept_subscription(&request).await.unwrap();
    let got = received(&mut shop).await;
    assert_eq!(got.iter().filter(|kind| **kind == acceptance).count(), 1);
}

/// The signer removes the app while sends of it are saved: the call that would send them says
/// so, sends nothing and isn't asked for again. An app opened again does the same.
#[tokio::test]
async fn test_saved_sends_of_a_removed_app_are_not_sent() {
    let w = World::new();
    let store = crate::common::store();
    let scopes = AppScopes::new().request().build().unwrap();
    let joined = w.join_with(
        &w.alice,
        "seller",
        scopes,
        Default::default(),
        Arc::clone(&store),
    );
    let mut seller = joined.await;
    let stall = Stall::before(&w, &w.alice, ALICE_ORIGIN);
    stall.set(ALL);
    let mut batches = Vec::new();
    for value in ["1", "2"] {
        let draft = draft(value, w.clock.now_ms());
        let sent = seller.send_request(w.bob_id(), draft).await.unwrap();
        batches.push(saved(&w, &seller, &sent.msg_id, &sent.delivery).await);
    }
    stall.set(None);
    let id = seller.app_id();
    remove(&w, id);
    assert!(seller.confirm_removed().await.unwrap());
    assert!(seller.kept_to_send());
    for opened_again in [false, true] {
        if opened_again {
            drop(seller);
            let clock = Arc::clone(&w.clock);
            seller = w
                .load_on_clock(&w.alice, Arc::clone(&store), id, clock)
                .await;
        }
        let sent = w.router.log().len();
        let error = seller.send_kept().await.unwrap_err();
        assert_eq!(error.refusal(), Some(&Refusal::AppRemoved), "{error:?}");
        assert!(!seller.kept_to_send());
        assert_eq!(w.router.log().len(), sent);
        assert_batches(&seller, &batches, false).await;
    }
}
