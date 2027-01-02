//! What the user does while their Dispatch doesn't answer: the first call is saved after its
//! try, each later one at once behind it, and all go by themselves, once each and in order
//! (Dispatch spec 8.2, 11).

use std::sync::{Arc, Mutex};

use paykit_lib::AttemptId;
use paykit_sdk::rail::Behaviour;
use paykit_sdk::{
    AllowanceRole, AllowanceStatus, AppScopes, CommitOutcome, ExecutorDecision, ExecutorPayOptions,
    HeldForUserReason, MessageDelivery, PayOptions, PayOutcome, Paykit, PaykitConfig, PaykitError,
    Refusal, RequestRef, RequestStatus, UserConfirmed,
};
use pubky_dispatch_client::app::{AppError, AppEvent, KeptBatchStatus};
use pubky_dispatch_client::clock::{Clock, TestClock};
use pubky_dispatch_client::store::StateStore;
use pubky_dispatch_client::testing::TestSigner;
use pubky_dispatch_client::transport::{BoxFuture, Request, Response, Transport, TransportError};

use crate::allowances::{accepted, alice_app, proposed, shop, terms};
use crate::common::{draft, request_from, FailingRecordReads, World, ALICE_ORIGIN, BOB_ORIGIN};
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
    fn sleep(&self, ms: u64) -> BoxFuture<'static, ()> {
        self.inner.sleep(ms)
    }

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
    let (mut shop, store) = Box::pin(stored_shop(&w)).await;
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

/// A receive sends what was saved, and the next `send_kept` the messages that waited for it.
#[tokio::test]
async fn test_saved_sends_that_a_receive_sent_have_their_messages_sent_after_it() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = Box::pin(shop(&w)).await;
    let stall = Stall::before(&w, &w.bob, BOB_ORIGIN);
    stall.set(ALL);
    let mut batches = Vec::new();
    for value in ["1", "2"] {
        let draft = draft(value, w.clock.now_ms());
        let sent = shop.send_request(w.alice_id(), draft).await.unwrap();
        batches.push(saved(&w, &shop, &sent.msg_id, &sent.delivery).await);
    }
    stall.set(None);
    shop.receive(None).await.unwrap();
    assert_batches(&shop, &batches, true).await;
    assert!(received(&mut wallet).await.is_empty());
    assert!(shop.kept_to_send());
    shop.send_kept().await.unwrap();
    assert!(!shop.kept_to_send());
    assert_eq!(
        received(&mut wallet).await,
        ["paykit.payment_request", "paykit.payment_request"]
    );
}

/// A shop on a store of its own, so that it can be opened again.
async fn stored_shop(w: &World) -> (Paykit, Arc<dyn StateStore>) {
    let store = crate::common::store();
    let scopes = AppScopes::new().request().build().unwrap();
    let joined = w.join_with(
        &w.bob,
        "shop",
        scopes,
        Default::default(),
        Arc::clone(&store),
    );
    (joined.await, store)
}

/// Requests whose batches a try couldn't send go with no flush once a read has sent the batches,
/// also in an app opened again. No read that fails or leaves them asks for a send.
#[tokio::test]
async fn test_saved_sends_go_by_themselves_once_a_read_sent_them() {
    for (requests, opened_again) in [(2, false), (1, false), (1, true), (2, true)] {
        let case = format!("{requests} requests, opened again: {opened_again}");
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let (mut shop, store) = Box::pin(stored_shop(&w)).await;
        let stall = Stall::before(&w, &w.bob, BOB_ORIGIN);
        stall.set(ALL);
        let mut batches = Vec::new();
        for _ in 0..requests {
            let draft = draft("1", w.clock.now_ms());
            let sent = shop.send_request(w.alice_id(), draft).await.unwrap();
            batches.push(saved(&w, &shop, &sent.msg_id, &sent.delivery).await);
        }
        // As a host does after its calls. The first try of the only one isn't made again.
        assert_eq!(shop.kept_to_send(), requests == 2, "{case}");
        if shop.kept_to_send() {
            shop.send_kept().await.unwrap();
        }
        if opened_again {
            let id = shop.app_id();
            drop(shop);
            let clock = Arc::clone(&w.clock);
            shop = w.load_on_clock(&w.bob, store, id, clock).await;
        }
        assert!(!shop.kept_to_send(), "{case}");
        shop.receive(None).await.unwrap_err();
        assert!(!shop.kept_to_send(), "{case}");
        stall.set(WRITES);
        let read = shop.receive(None).await.unwrap().report;
        let waits = |event: &AppEvent| matches!(event, AppEvent::KeptBatchesWaiting { .. });
        assert!(read.events.iter().any(waits), "{case}");
        assert!(!shop.kept_to_send(), "{case}");
        assert_batches(&shop, &batches, false).await;

        stall.set(None);
        shop.receive(None).await.unwrap();
        assert_batches(&shop, &batches, true).await;
        assert!(shop.kept_to_send(), "{case}");
        shop.send_kept().await.unwrap();
        assert!(!shop.kept_to_send(), "{case}");
        let all = vec!["paykit.payment_request"; requests];
        assert_eq!(received(&mut wallet).await, all, "{case}");
        // Nothing waits any more.
        shop.receive(None).await.unwrap();
        assert!(!shop.kept_to_send(), "{case}");
    }
}

/// Only what a [`Paykit::send_kept`] leaves is to be sent after the next read.
#[tokio::test]
async fn test_saved_sends_left_by_a_send_go_after_the_next_read() {
    for answers in [true, false] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = Box::pin(shop(&w)).await;
        let stall = Stall::before(&w, &w.bob, BOB_ORIGIN);
        stall.set(ALL);
        for _ in 0..2 {
            let draft = draft("1", w.clock.now_ms());
            shop.send_request(w.alice_id(), draft).await.unwrap();
        }
        if answers {
            stall.set(None);
        }
        shop.send_kept().await.unwrap();
        assert!(!shop.kept_to_send(), "{answers}");
        stall.set(None);
        shop.receive(None).await.unwrap();
        assert_eq!(shop.kept_to_send(), !answers);
        shop.send_kept().await.unwrap();
        let both = ["paykit.payment_request"; 2];
        assert_eq!(received(&mut wallet).await, both, "{answers}");
    }
}

/// A [`Paykit::send_kept`] that fails once the saved writes went is asked for again after the next
/// read, and the message goes once.
#[tokio::test]
async fn test_saved_sends_left_by_a_send_that_failed_go_after_the_next_read() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let store = Arc::new(FailingRecordReads::default());
    let scopes = AppScopes::new().request().build().unwrap();
    let shared = Arc::clone(&store) as Arc<dyn StateStore>;
    let joined = w.join_with(&w.bob, "shop", scopes, Default::default(), shared);
    let mut shop = Box::pin(joined).await;
    let stall = Stall::before(&w, &w.bob, BOB_ORIGIN);
    stall.set(ALL);
    let draft = draft("1", w.clock.now_ms());
    let sent = shop.send_request(w.alice_id(), draft).await.unwrap();
    let batch = saved(&w, &shop, &sent.msg_id, &sent.delivery).await;
    stall.set(None);

    // The messages that wait can't be listed.
    store.fail_next_scan(b"out/");
    let error = shop.send_kept().await.unwrap_err();
    assert!(
        matches!(error, PaykitError::Client(AppError::Store(_))),
        "{error:?}"
    );
    assert_batches(&shop, &[batch], true).await;
    assert!(!shop.kept_to_send());
    assert!(received(&mut wallet).await.is_empty());

    shop.receive(None).await.unwrap();
    assert!(shop.kept_to_send());
    shop.send_kept().await.unwrap();
    assert!(!shop.kept_to_send());
    assert_eq!(received(&mut wallet).await, ["paykit.payment_request"]);
    shop.receive(None).await.unwrap();
    assert!(!shop.kept_to_send());
    shop.flush().await.unwrap();
    assert!(received(&mut wallet).await.is_empty());
}

/// A later call whose write is accepted has sent what was saved before it: the message that waited
/// goes with no read and no flush.
#[tokio::test]
async fn test_saved_sends_go_by_themselves_once_a_later_write_sent_them() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = Box::pin(shop(&w)).await;
    let sale = draft("1", w.clock.now_ms());
    let request = request_from(&mut shop, w.alice_id(), sale).await;
    let sale = shop.payee_activity().await.unwrap()[0].record;
    received(&mut wallet).await;
    let paid = wallet.pay_request(&request, PayOptions::default());
    let paid = Box::pin(paid).await.outcome.unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    received(&mut shop).await;
    let stall = Stall::before(&w, &w.bob, BOB_ORIGIN);
    stall.set(ALL);
    let draft = draft("2", w.clock.now_ms());
    let sent = shop.send_request(w.alice_id(), draft).await.unwrap();
    let batch = saved(&w, &shop, &sent.msg_id, &sent.delivery).await;
    assert!(!shop.kept_to_send());

    stall.set(None);
    assert!(shop.confirm_payment(&sale).await.unwrap().is_some());
    assert_batches(&shop, &[batch], true).await;
    assert!(shop.kept_to_send());
    shop.send_kept().await.unwrap();
    assert!(!shop.kept_to_send());
    let got = received(&mut wallet).await;
    assert!(
        got.iter().any(|kind| kind == "paykit.payment_request"),
        "{got:?}"
    );
}

/// Bringing the payments up to date sends what was saved as a receive does: the messages that waited
/// go with no read and no flush, also where it didn't get to all that was saved.
#[tokio::test]
async fn test_saved_sends_go_by_themselves_once_a_resume_sent_them() {
    // A resume tries the saved writes twice, four each time.
    for requests in [1, 10] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = Box::pin(shop(&w)).await;
        let stall = Stall::before(&w, &w.bob, BOB_ORIGIN);
        stall.set(ALL);
        let (mut messages, mut batches) = (Vec::new(), Vec::new());
        for _ in 0..requests {
            let draft = draft("1", w.clock.now_ms());
            let sent = shop.send_request(w.alice_id(), draft).await.unwrap();
            batches.push(saved(&w, &shop, &sent.msg_id, &sent.delivery).await);
            messages.push(sent.msg_id);
        }
        if shop.kept_to_send() {
            shop.send_kept().await.unwrap();
        }
        // While the Dispatch is silent, no resume asks for a send.
        for _ in 0..2 {
            shop.resume_payments().await.unwrap();
            assert!(!shop.kept_to_send(), "{requests}");
        }
        assert_batches(&shop, &batches, false).await;

        stall.set(None);
        shop.resume_payments().await.unwrap();
        let (went, left) = batches.split_at(requests.min(8));
        assert_batches(&shop, went, true).await;
        assert_batches(&shop, left, false).await;
        assert!(received(&mut wallet).await.is_empty(), "{requests}");
        assert!(shop.kept_to_send(), "{requests}");
        send_saved(&mut shop, left, &messages).await;
        let all = vec!["paykit.payment_request"; requests];
        assert_eq!(received(&mut wallet).await, all);
        // Nothing waits any more.
        shop.resume_payments().await.unwrap();
        assert!(!shop.kept_to_send(), "{requests}");
    }
}

/// With nothing saved, a resume asks for no send, whether the Dispatch answers or not.
#[tokio::test]
async fn test_saved_sends_resume_with_nothing_saved_asks_for_none() {
    let w = World::new();
    let mut shop = Box::pin(shop(&w)).await;
    let stall = Stall::before(&w, &w.bob, BOB_ORIGIN);
    for part in [None, ALL] {
        stall.set(part);
        shop.resume_payments().await.unwrap();
        assert!(!shop.kept_to_send(), "{part:?}");
    }
}

/// A cancellation made again sends the saved one, which the payee then gets with no read and no
/// flush, though the call itself is refused.
#[tokio::test]
async fn test_saved_sends_cancellation_made_again_goes_by_itself() {
    for recurring in [false, true] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let now = w.clock.now_ms();
        let asked = match recurring {
            true => monthly(now, None),
            false => draft("1", now),
        };
        let request = request_from(&mut shop, w.alice_id(), asked).await;
        received(&mut wallet).await;
        let stall = Stall::before(&w, &w.alice, ALICE_ORIGIN);
        stall.set(WRITES);
        let kept = Box::pin(wallet.cancel_request(&request, None)).await;
        assert!(kept.unwrap_err().kept_batch().is_some(), "{recurring}");
        assert!(!wallet.kept_to_send(), "{recurring}");

        stall.set(None);
        let again = Box::pin(wallet.cancel_request(&request, None)).await;
        assert_eq!(again.unwrap_err().refusal(), Some(&Refusal::Cancelled));
        assert!(received(&mut shop).await.is_empty(), "{recurring}");
        assert!(wallet.kept_to_send(), "{recurring}");
        wallet.send_kept().await.unwrap();
        assert!(!wallet.kept_to_send(), "{recurring}");
        let cancellation = ["paykit.payment_request_cancellation"];
        assert_eq!(received(&mut shop).await, cancellation, "{recurring}");
    }
}

/// A payee unblocks a payer and sends them a request in one stall: once it ends, the request
/// goes with the unblock.
#[tokio::test]
async fn test_saved_sends_request_behind_a_saved_unblock_goes_with_it() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let scopes = AppScopes::new()
        .request()
        .manage_contacts()
        .build()
        .unwrap();
    let mut seller = w.join(&w.bob, "seller", scopes).await;
    seller.block(&w.alice_id()).await.unwrap();
    seller.receive(None).await.unwrap();
    let stall = Stall::before(&w, &w.bob, BOB_ORIGIN);
    stall.set(ALL);
    seller.unblock(&w.alice_id()).await.unwrap();
    let draft = draft("1", w.clock.now_ms());
    let sent = seller.send_request(w.alice_id(), draft).await.unwrap();
    let batch = saved(&w, &seller, &sent.msg_id, &sent.delivery).await;
    stall.set(None);
    send_saved(&mut seller, &[batch], &[sent.msg_id]).await;
    assert_eq!(received(&mut wallet).await, ["paykit.payment_request"]);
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

/// Alice's wallet, which executes two Allowances with bob's shop, and what it pays under them
/// with nothing asked of its user: a one-time request under each, and a subscription's first
/// Billing Period under the first.
struct Automatic {
    w: World,
    store: Arc<dyn StateStore>,
    wallet: Paykit,
    shop: Paykit,
    allowances: [[u8; 32]; 2],
    requests: [RequestRef; 2],
    subscription: RequestRef,
    /// The payments of the second request and of the period, where they wait before their
    /// handoff already.
    waiting: Option<[AttemptId; 2]>,
}

impl Automatic {
    async fn new(waiting: bool) -> Self {
        let store = crate::common::store();
        let config = PaykitConfig::default();
        let granted = crate::allowance_executor::first_grant_on(Arc::clone(&store), config);
        let (w, mut wallet, mut shop, first) = Box::pin(granted).await;
        let terms = crate::allowance_executor::terms();
        let confirmed = UserConfirmed::new();
        let second = wallet.propose_executable_allowance(w.bob_id(), terms, confirmed);
        let second = Box::pin(second).await.unwrap();
        received(&mut shop).await;
        let offers = shop.allowances().await.unwrap().entries;
        let mut offers = offers.iter();
        let offer = offers.find(|offer| offer.allowance_id == second.allowance_id);
        Box::pin(shop.accept_allowance(&offer.unwrap().record))
            .await
            .unwrap();
        received(&mut wallet).await;
        Box::pin(wallet.resume_allowance_executor(&second.record))
            .await
            .unwrap();
        let now = w.clock.now_ms();
        let mut requests = Vec::new();
        for asked in [draft("1", now), draft("2", now), monthly(now, None)] {
            requests.push(request_from(&mut shop, w.alice_id(), asked).await);
        }
        received(&mut wallet).await;
        let [one, other, subscription] = requests.try_into().unwrap();
        Box::pin(wallet.accept_subscription_under_allowance(&subscription, &first))
            .await
            .unwrap();
        received(&mut shop).await;
        let mut automatic = Self {
            w,
            store,
            wallet,
            shop,
            allowances: [first, second.record],
            requests: [one, other],
            subscription,
            waiting: None,
        };
        if waiting {
            automatic.waiting = Some(automatic.staged().await);
        }
        automatic
    }

    /// The payments of the second request and of the period, left waiting before their handoff.
    async fn staged(&mut self) -> [AttemptId; 2] {
        let allow = |_ctx| async { ExecutorDecision::Allow(ExecutorPayOptions::default()) };
        let waits = |_staged| async { CommitOutcome::Pending };
        let (request, allowance) = (&self.requests[1], &self.allowances[1]);
        let paid = self
            .wallet
            .pay_under_allowance_staged(request, allowance, allow, waits);
        let request = Box::pin(paid).await.outcome.unwrap();
        let (subscription, period) = (&self.subscription, january());
        let paid =
            self.wallet
                .pay_period_under_allowance_staged(subscription, &period, allow, waits);
        let period = Box::pin(paid).await.outcome.unwrap();
        [request, period].map(|staged| {
            assert!(matches!(staged, PayOutcome::Pending { .. }), "{staged:?}");
            staged.attempt_id()
        })
    }

    /// The user rejects the first request, ends the second Allowance and cancels the
    /// subscription. Returns the batches that save the three.
    async fn stops(&mut self) -> [[u8; 16]; 3] {
        let rejected = Box::pin(self.wallet.reject_request(&self.requests[0], None)).await;
        let rejected = rejected.unwrap_err().kept_batch();
        self.w.clock.advance_ms(1);
        let ended = Box::pin(self.wallet.end_allowance(&self.allowances[1])).await;
        let ended = batch_of(&self.w, &self.wallet, &ended.unwrap()).await;
        let cancelled = Box::pin(self.wallet.cancel_request(&self.subscription, None)).await;
        let cancelled = cancelled.unwrap_err().kept_batch();
        [
            rejected.expect("the rejection is saved"),
            ended,
            cancelled.expect("the cancellation is saved"),
        ]
    }

    /// The wallet closes and opens again.
    async fn reopen(self) -> Self {
        let id = self.wallet.app_id();
        drop(self.wallet);
        let (store, clock) = (Arc::clone(&self.store), Arc::clone(&self.w.clock));
        let load = self.w.load_on_clock(&self.w.alice, store, id, clock);
        let wallet = Box::pin(load).await;
        Self { wallet, ..self }
    }

    /// Every automatic way to pay, once: the payment of each request and of the period, and a
    /// resume. Returns what the three payments answered.
    async fn pays(&mut self) -> [paykit_sdk::Result<PayOutcome>; 3] {
        let [one, other] = &self.requests;
        let paid = self.wallet.pay_under_allowance(one, &self.allowances[0]);
        let one = Box::pin(paid).await.outcome;
        let (other, period) = if let Some([other, period]) = self.waiting {
            (
                Box::pin(self.wallet.fund_staged_attempt(other)).await,
                Box::pin(self.wallet.fund_staged_attempt(period)).await,
            )
        } else {
            let paid = self.wallet.pay_under_allowance(other, &self.allowances[1]);
            let other = Box::pin(paid).await.outcome;
            let (subscription, period) = (&self.subscription, january());
            let paid = self
                .wallet
                .pay_period_under_allowance(subscription, &period);
            (other, Box::pin(paid).await.outcome)
        };
        Box::pin(self.wallet.resume_payments()).await.unwrap();
        [one, other, period]
    }

    /// [`Automatic::pays`], none of the three being paid. Returns why.
    async fn pays_nothing(&mut self, case: &str) -> [Option<Refusal>; 3] {
        let answers = self.pays().await;
        assert!(
            self.w.rail.all_pay_calls().is_empty(),
            "{case}: {answers:?}"
        );
        answers.map(|answer| answer.err().and_then(|error| error.refusal().cloned()))
    }
}

/// The user stops three automatic payments in a stall: they reject a request, end an Allowance
/// and cancel a subscription. The app closes before anything of it went. Opened again, it pays
/// none of the three, while nothing is answered, while only reads are, and once all is, before
/// the stops went and after. Each stop is recorded and reaches the payee once.
#[tokio::test]
async fn test_saved_sends_stop_automatic_payments_over_a_restart() {
    let left_to_the_user = || Some(Refusal::HeldForUser(HeldForUserReason::HeldFromAutomatic));
    for waiting in [false, true] {
        let mut s = Box::pin(Automatic::new(waiting)).await;
        let stall = Stall::before(&s.w, &s.w.alice, ALICE_ORIGIN);
        stall.set(ALL);
        let batches = s.stops().await;
        let mut s = s.reopen().await;
        for part in [ALL, WRITES, None] {
            let case = format!("waiting: {waiting}, silent: {part:?}");
            stall.set(part);
            assert_batches(&s.wallet, &batches, false).await;
            if part.is_some() {
                Box::pin(s.wallet.receive(None)).await.unwrap();
            }
            let [rejected, ended, cancelled] = s.pays_nothing(&case).await;
            // Once the feed was read, only the stops hold the payments back.
            if part != ALL {
                assert_eq!(rejected, left_to_the_user(), "{case}");
            }
            if part != ALL && !waiting {
                assert_eq!(ended, Some(Refusal::AllowanceEnded), "{case}");
                assert_eq!(cancelled, Some(Refusal::Cancelled), "{case}");
            }
        }

        let case = format!("waiting: {waiting}, sent");
        crate::common::receive_and_send(&mut s.wallet).await;
        assert_batches(&s.wallet, &batches, true).await;
        for (request, status) in [
            (&s.requests[0], RequestStatus::Rejected),
            (&s.subscription, RequestStatus::Cancelled),
        ] {
            let view = s.wallet.request(request).await.unwrap();
            assert_eq!(view.status, status, "{case}");
        }
        let view = s.wallet.allowance(&s.allowances[1]).await.unwrap();
        assert_eq!(view.status, AllowanceStatus::Ended, "{case}");
        assert!(!view.end_not_recorded, "{case}");
        // Of different things, the three have no order among them.
        let mut told = received(&mut s.shop).await;
        told.sort();
        let stops = [
            "paykit.allowance_end",
            "paykit.payment_request_cancellation",
            "paykit.payment_request_rejection",
        ];
        assert_eq!(told, stops, "{case}");
        s.pays_nothing(&case).await;
        crate::common::receive_and_send(&mut s.wallet).await;
        s.pays_nothing(&case).await;
        assert!(received(&mut s.shop).await.is_empty(), "{case}");
    }
}

/// The same with no stop: the app pays each of the three once, by itself. A payment that waits
/// before its handoff goes while only reads are answered.
#[tokio::test]
async fn test_saved_sends_automatic_payments_go_over_a_restart_without_a_stop() {
    for waiting in [false, true] {
        let s = Box::pin(Automatic::new(waiting)).await;
        let stall = Stall::before(&s.w, &s.w.alice, ALICE_ORIGIN);
        stall.set(ALL);
        let mut s = s.reopen().await;
        for part in [ALL, WRITES] {
            stall.set(part);
            Box::pin(s.wallet.receive(None)).await.unwrap();
            let answers = s.pays().await;
            let paid = !s.w.rail.all_pay_calls().is_empty();
            assert_eq!(paid, waiting && part == WRITES, "{part:?}: {answers:?}");
        }
        stall.set(None);
        // An attempt whose batch was saved in the stall ends first, with nothing paid.
        let mut answers = Vec::new();
        for _ in 0..2 {
            crate::common::receive_and_send(&mut s.wallet).await;
            answers.extend(s.pays().await);
        }
        let paid = s.w.rail.all_executions();
        assert_eq!(paid.len(), 3, "waiting: {waiting}: {answers:?}");
        assert!(paid.values().all(|times| *times == 1), "{paid:?}");
        assert_eq!(s.w.rail.all_pay_calls(), paid, "waiting: {waiting}");
    }
}
